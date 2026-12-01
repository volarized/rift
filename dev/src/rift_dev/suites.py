"""Run the Rust test suites: unit, live, and corpus, from sources or from an archive.

An archive is a nextest build archive CI compiled once and hands to the jobs that
run from it; without one, each suite compiles what it runs.
"""

from __future__ import annotations

import json
import os
import shlex
from collections.abc import Sequence
from enum import StrEnum
from pathlib import Path

from rift_dev import doctest_run, nextest_run
from rift_dev.build_run import run as run_cargo_build
from rift_dev.commands import REPOSITORY, CargoCommand
from rift_dev.config import CorpusName

# `generate-check` validates the generated client's bytes, so coverage measures
# the Rust source maintained by hand.
GENERATED_CLIENT = r"(^|/)crates/rift-cloud-client/src/generated\.rs$"
COVERAGE_FLOOR = "86"

# Every cache directory tag opens with this fixed signature, the MD5 of
# `.IsCacheDirectory` (https://bford.info/cachedir/). `cargo clean --target-dir`
# reads those 43 bytes and refuses a directory without them. Cargo writes the tag
# only when it creates a target directory itself.
CACHEDIR_TAG = (
    "Signature: 8a477f597d28d172789f06886806bc55\n"
    "# This file is a cache directory tag created by cargo.\n"
    "# For information about cache directory tags see https://bford.info/cachedir/\n"
)

COVERAGE_ENV_TARGET = REPOSITORY / "target/llvm-cov-tracing-opentelemetry"
TRACING_OPENTELEMETRY = "tracing-opentelemetry"


def doctest() -> None:
    """Runs Rust documentation examples with the dev appliance collector."""
    doctest_run.run(
        CargoCommand("test", "--doc", "--workspace", "--all-features", "--locked")
    )


def coverage_target(target: Path | None = None) -> None:
    """Creates the directory cargo-llvm-cov builds into and nextest extracts into.

    Nextest will not create it, so it exists before an archive run. cargo-llvm-cov
    cleans stale objects through `cargo clean`, which refuses a directory carrying
    no `CACHEDIR.TAG`, and cargo-llvm-cov only warns: a report taken over the
    uncleaned directory counts every source file twice, once from a stale object
    with no hits, and the floor fails on a green suite.
    """
    if target is None:
        target = Path(
            os.environ.get(
                "CARGO_LLVM_COV_TARGET_DIR", REPOSITORY / "target/llvm-cov-target"
            )
        )
    target.mkdir(parents=True, exist_ok=True)
    tag = target / "CACHEDIR.TAG"
    if not tag.is_file():
        tag.write_text(CACHEDIR_TAG, encoding="utf-8")


def parse_coverage_environment(output: str) -> dict[str, str]:
    """Parse cargo-llvm-cov's shell-escaped `show-env --sh` output."""
    try:
        tokens = shlex.split(output, comments=False, posix=True)
    except ValueError as error:
        raise ValueError(
            "cargo llvm-cov show-env returned invalid shell output"
        ) from error
    if not tokens or len(tokens) % 2:
        raise ValueError("cargo llvm-cov show-env returned invalid shell output")

    environment: dict[str, str] = {}
    for operation, assignment in zip(tokens[::2], tokens[1::2], strict=True):
        name, separator, value = assignment.partition("=")
        if (
            operation != "export"
            or not separator
            or not name.isascii()
            or not name.isidentifier()
        ):
            raise ValueError("cargo llvm-cov show-env returned invalid shell output")
        if name in environment:
            raise ValueError("cargo llvm-cov show-env repeated an environment variable")
        environment[name] = value
    return environment


def coverage_environment(
    packages: Sequence[str] = (TRACING_OPENTELEMETRY,),
) -> dict[str, str]:
    """Return coverage variables for selected dependency packages."""
    coverage_target(COVERAGE_ENV_TARGET)
    output = (
        CargoCommand(
            "llvm-cov",
            "show-env",
            "--sh",
            "--dep-coverage",
            ",".join(packages),
        )
        .with_env(CARGO_TARGET_DIR=str(COVERAGE_ENV_TARGET))
        .output()
    )
    environment = parse_coverage_environment(output)
    environment["CARGO_TARGET_DIR"] = str(COVERAGE_ENV_TARGET)
    return environment


def coverage_report(arguments: Sequence[str]) -> None:
    """Write a report, using the isolated target for tracing-opentelemetry."""
    packages_selected: list[str] = []
    for index, argument in enumerate(arguments):
        if argument.startswith("--dep-coverage="):
            packages = argument.partition("=")[2]
        elif argument == "--dep-coverage" and index + 1 < len(arguments):
            packages = arguments[index + 1]
        else:
            continue
        packages_selected.extend(packages.replace(",", " ").split())

    command = CargoCommand("llvm-cov", "report", *arguments)
    if TRACING_OPENTELEMETRY in packages_selected:
        command.with_env(
            **coverage_environment(tuple(dict.fromkeys(packages_selected)))
        )
    command.run()


def archive_selection(archive: Path | None, sources: list[str]) -> list[str]:
    """The nextest arguments that select `archive`, or `sources` without one."""
    if archive is None:
        return sources
    return [
        "--archive-file",
        str(archive),
        "--extract-overwrite",
        "--workspace-remap",
        ".",
    ]


def coverage_percentage(report: str) -> float:
    """Read the weighted line total from LLVM's completed LCOV file records."""
    files: set[str] = set()
    current: str | None = None
    totals: dict[str, int] = {}
    count = 0
    covered = 0
    for line in report.splitlines():
        if line.startswith("SF:"):
            path = line[3:]
            if current is not None or not path or path in files:
                raise ValueError("coverage report has an invalid source record")
            current = path
        elif line == "end_of_record":
            if current is None or set(totals) != {"LF", "LH"}:
                raise ValueError("coverage report has no complete line totals")
            found, hit = totals["LF"], totals["LH"]
            if hit > found:
                raise ValueError("coverage report has invalid line totals")
            count += found
            covered += hit
            files.add(current)
            current = None
            totals = {}
        elif line.startswith(("LF:", "LH:")):
            field, value = line.split(":", 1)
            if (
                current is None
                or field in totals
                or not value.isascii()
                or not value.isdecimal()
            ):
                raise ValueError("coverage report has invalid line totals")
            totals[field] = int(value)
        elif current is None and line:
            raise ValueError("coverage report has data outside a source record")
    if current is not None or not files:
        raise ValueError("coverage report has no complete source records")
    return covered * 100 / count if count else 0.0


def unit(*, report: bool = True) -> None:
    """Run the unit suite once and optionally write and check its report.

    Unit tests use local fixtures and require no language servers or model
    downloads. `cargo llvm-cov nextest` cleans before it runs: cargo-llvm-cov 0.8.7
    removes the measured crates' artifacts and every profraw file unless
    `--no-clean` is passed, so the suite runs no separate clean.
    """
    coverage_target()
    nextest_run.run(
        CargoCommand(
            "llvm-cov",
            "nextest",
            "--no-report",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--locked",
            "--profile",
            os.environ.get("NEXTEST_PROFILE", "ci"),
            "--no-tests",
            "fail",
        )
    )

    if report:
        unit_report()


def unit_report() -> None:
    """Write the unit LCOV report and enforce its line coverage floor."""
    coverage_report(
        [
            "--ignore-filename-regex",
            GENERATED_CLIENT,
            "--lcov",
            "--output-path",
            "lcov.info",
        ]
    )
    require_floor(REPOSITORY / "lcov.info")


def require_floor(report: Path) -> None:
    """Fail when `report`'s line coverage is below `COVERAGE_FLOOR`."""
    percentage = coverage_percentage(report.read_text(encoding="utf-8"))
    print(f"line coverage {percentage:.2f}% (floor {COVERAGE_FLOOR}%)")
    if percentage < float(COVERAGE_FLOOR):
        raise ValueError(f"line coverage {percentage:.2f}% is below {COVERAGE_FLOOR}%")


class TestGroup(StrEnum):
    """A set of workspace packages one CI test job builds and runs."""

    MCP = "mcp"
    ANALYSIS = "analysis"
    CLI = "cli"
    SERVER = "server"


# `server` holds every workspace package no other group names, so a new crate is
# tested without an edit here. The `election` test group runs `rift`'s server and
# proxy suites one at a time, so `cli` holds `rift` alone.
GROUP_PACKAGES: dict[TestGroup, tuple[str, ...]] = {
    TestGroup.MCP: ("rift-mcp",),
    TestGroup.ANALYSIS: ("rift-analysis", "rift-syntax", "rift-search", "rift-ranking"),
    TestGroup.CLI: ("rift",),
}


def group_packages(group: TestGroup, workspace: Sequence[str]) -> list[str]:
    """The packages `group` holds among the `workspace` package names.

    >>> workspace = ["rift", "rift-analysis", "rift-index", "rift-mcp", "rift-ranking", "rift-search", "rift-syntax", "xtask"]
    >>> [group_packages(group, workspace) for group in TestGroup]
    [['rift-mcp'], ['rift-analysis', 'rift-syntax', 'rift-search', 'rift-ranking'], ['rift'], ['rift-index', 'xtask']]
    >>> group_packages(TestGroup.CLI, ["rift-mcp"])
    Traceback (most recent call last):
    ...
    ValueError: test groups name packages outside the workspace: rift, rift-analysis, rift-ranking, rift-search, rift-syntax
    """
    named = [package for packages in GROUP_PACKAGES.values() for package in packages]
    unknown = sorted(set(named) - set(workspace))
    if unknown:
        raise ValueError(
            f"test groups name packages outside the workspace: {', '.join(unknown)}"
        )
    if group is TestGroup.SERVER:
        return sorted(set(workspace) - set(named))
    return list(GROUP_PACKAGES[group])


def group_selection(group: TestGroup) -> list[str]:
    """Cargo's `-p` selection of `group`, with every target and feature."""
    metadata = json.loads(
        CargoCommand(
            "metadata", "--no-deps", "--format-version", "1", "--locked"
        ).output()
    )
    workspace = [package["name"] for package in metadata["packages"]]
    selection = [
        argument
        for package in group_packages(group, workspace)
        for argument in ("-p", package)
    ]
    return [*selection, "--all-targets", "--all-features", "--locked"]


def group_unit(group: TestGroup, lcov: Path | None) -> None:
    """Run `group`'s unit tests, under coverage when `lcov` names where the report goes.

    The build writes Cargo's timing report, which CI keeps with the test results.
    """
    run = [
        *group_selection(group),
        "--timings",
        "--profile",
        os.environ.get("NEXTEST_PROFILE", "ci"),
        "--no-tests",
        "fail",
    ]
    if lcov is None:
        nextest_run.run(CargoCommand("nextest", "run", *run))
        return
    coverage_target()
    nextest_run.run(CargoCommand("llvm-cov", "nextest", "--no-report", *run))
    coverage_report(
        [
            "--ignore-filename-regex",
            GENERATED_CLIENT,
            "--lcov",
            "--output-path",
            str(lcov),
        ]
    )


def group_live(group: TestGroup, *, coverage: bool) -> None:
    """Run `group`'s live suites from the build its unit tests used.

    `coverage` names the instrumented build `group_unit` made with a report path, so
    no test binary compiles twice; that report is written before these suites
    run, so they add no coverage.
    """
    run = [*group_selection(group), "--profile", "live", "--no-tests", "fail"]
    command = (
        CargoCommand("llvm-cov", "nextest", "--no-report", *run)
        if coverage
        else CargoCommand("nextest", "run", *run)
    )
    nextest_run.run(command.with_env(RIFT_ENGINE_LIVE="1", RIFT_LIVE_SEARCH="1"))


def coverage_merge(output: Path, reports: Sequence[Path]) -> None:
    """Merge `reports` per line into `output` and enforce the line coverage floor.

    The floor reads the merged report's lines, the `DA:` records Codecov counts.
    """
    CargoCommand(
        "xtask", "coverage-merge", "--output", str(output), *map(str, reports)
    ).run()
    require_floor(output)


def live() -> None:
    """Runs the live suites, which drive real language engines and the model hub.

    They read the same build the unit suites do: what they exercise is the
    engine, not the speed of Rift's own code. They report no coverage. Measured
    against the unit report on one tree, the eight live tests reach three lines
    it does not, out of 78,757.
    """
    nextest_run.run(
        CargoCommand(
            "nextest",
            "run",
            "--profile",
            "live",
            "--no-tests",
            "fail",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--locked",
        ).with_env(RIFT_ENGINE_LIVE="1", RIFT_LIVE_SEARCH="1")
    )


def corpus(name: CorpusName, test_name: str | None, archive: Path | None) -> None:
    """Runs one repository's corpus suite, or one test of it, collecting coverage."""
    coverage_target()
    binary = f"corpus_{name}"
    if archive is None:
        selection = [
            "--locked",
            "-p",
            "rift",
            "--test",
            binary,
            "--cargo-profile",
            "corpus",
        ]
    else:
        selection = [
            *archive_selection(archive, []),
            "-E",
            f"binary(={binary})",
        ]
    command = CargoCommand(
        "llvm-cov",
        "nextest",
        "--no-report",
        "--profile",
        "corpus",
        "--no-tests",
        "fail",
        "--run-ignored",
        "all",
        *selection,
    )
    if test_name:
        command.with_args("--", "--exact", test_name)
    nextest_run.run(command)


def nextest(
    arguments: list[str],
    *,
    coverage: bool = False,
    coverage_env: bool = False,
    coverage_env_clean: bool = False,
) -> None:
    """Runs a nextest suite, with optional llvm-cov coverage."""
    if coverage and coverage_env:
        raise ValueError(
            "The --coverage and --coverage-env options cannot be combined."
        )
    if coverage_env_clean and not coverage_env:
        raise ValueError("The --coverage-env-clean option requires --coverage-env.")
    if coverage_env:
        if not arguments or arguments[0] != "run":
            raise ValueError("The --coverage-env option requires the run operation.")
        environment = coverage_environment()
        if coverage_env_clean:
            CargoCommand("llvm-cov", "clean", "--workspace").with_env(
                **environment
            ).run()
        nextest_run.run(CargoCommand("nextest", *arguments).with_env(**environment))
        return
    if coverage:
        if not arguments or arguments[0] != "run":
            raise ValueError("The --coverage option requires the run operation.")
        nextest_run.run(
            CargoCommand("llvm-cov", "nextest", "--no-report", *arguments[1:])
        )
        return
    if arguments and arguments[0] == "archive":
        run_cargo_build(arguments[1:], cargo_arguments=("nextest", "archive"))
    elif arguments and arguments[0] == "run":
        nextest_run.run(CargoCommand("nextest", *arguments))
    else:
        CargoCommand("nextest", *arguments).run()
