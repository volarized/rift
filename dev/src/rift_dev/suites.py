"""Run the Rust test suites: unit, live, and corpus, from sources or from an archive.

An archive is a nextest build archive CI compiled once and hands to the jobs that
run from it; without one, each suite compiles what it runs.
"""

from __future__ import annotations

import json
import os
import shlex
from collections.abc import Mapping, Sequence
from enum import StrEnum
from pathlib import Path

from rift_dev import doctest_run, nextest_run
from rift_dev.build_run import run as run_cargo_build
from rift_dev.commands import REPOSITORY, CargoCommand
from rift_dev.config import TestCorpusName
from rift_dev.corpus_cache import index_pins
from rift_dev.report_paths import output_directory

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
        target = coverage_directory()
    target.mkdir(parents=True, exist_ok=True)
    tag = target / "CACHEDIR.TAG"
    if not tag.is_file():
        tag.write_text(CACHEDIR_TAG, encoding="utf-8")


def coverage_directory(environment: Mapping[str, str] | None = None) -> Path:
    """The directory an instrumented build writes and its report reads."""
    source = os.environ if environment is None else environment
    if configured := source.get("CARGO_LLVM_COV_TARGET_DIR"):
        return REPOSITORY / configured
    return output_directory(source) / "llvm-cov-target"


def coverage_isolation(target: Path) -> dict[str, str]:
    """Keep cargo-llvm-cov's build, archive, clean and report to `target` alone.

    cargo-llvm-cov instruments through its rustc wrapper, which no Cargo
    fingerprint records, so only a separate directory keeps instrumented objects
    apart from an ordinary build's. A build directory configured elsewhere
    (`CARGO_BUILD_BUILD_DIR` or `build.build-dir`) is shared by both: the run reuses
    uninstrumented objects as fresh, and the report reads a fraction of the lines.

    """
    return {
        "CARGO_TARGET_DIR": str(target),
        "CARGO_LLVM_COV_TARGET_DIR": str(target),
        "CARGO_BUILD_BUILD_DIR": str(target),
    }


def coverage_command(*arguments: str) -> CargoCommand:
    """`cargo llvm-cov` with `arguments`, isolated to the coverage directory."""
    return CargoCommand("llvm-cov", *arguments).with_env(
        **coverage_isolation(coverage_directory())
    )


def coverage_clean() -> None:
    """Remove the workspace's instrumented objects and profiles before a measured run.

    The run builds through `cargo llvm-cov show-env`, which cleans nothing, so
    profiles of earlier runs would otherwise add their counts to this report. A
    local rerun therefore rebuilds the workspace's instrumented crates.
    """
    coverage_target()
    coverage_command("clean", "--workspace").run()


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
    target = output_directory() / "llvm-cov-tracing-opentelemetry"
    coverage_target(target)
    output = (
        CargoCommand(
            "llvm-cov",
            "show-env",
            "--sh",
            "--dep-coverage",
            ",".join(packages),
        )
        .with_env(**coverage_isolation(target))
        .output()
    )
    return parse_coverage_environment(output) | coverage_isolation(target)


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

    command = coverage_command("report", *arguments)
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


def unit(*, report: bool = True) -> None:
    """Run every CI unit test group under coverage."""
    lcov = output_directory() / "lcov.info"
    groups_unit(tuple(JOB_GROUPS.values()), lcov, report=report)
    if report:
        coverage_merge(lcov, [lcov])


class TestGroup(StrEnum):
    """Tests that run together under one time limit: those of its workspace packages.

    The eight `overlay` groups run a part of the tests of a package `server` holds, and
    `server` the rest. `analysis-edits` and `analysis-modules` run a part of the tests of
    two packages `analysis` holds, and `analysis` the rest. `mcp-worktrees` and
    `mcp-integration` run a part of the tests of the package `mcp` holds, and `mcp` the rest.
    `cli-proxy` and `cli-server` share the two packages of `cli` with it.
    """

    MCP = "mcp"
    MCP_WORKTREES = "mcp-worktrees"
    MCP_INTEGRATION = "mcp-integration"
    ANALYSIS = "analysis"
    ANALYSIS_EDITS = "analysis-edits"
    ANALYSIS_MODULES = "analysis-modules"
    CLI = "cli"
    CLI_PROXY = "cli-proxy"
    CLI_SERVER = "cli-server"
    SERVER = "server"
    OVERLAY_RUST_ANGULAR = "overlay-rust-angular"
    OVERLAY_RUST_ANGULAR_CHECKOUTS = "overlay-rust-angular-checkouts"
    OVERLAY_PYTHON = "overlay-python"
    OVERLAY_PYTHON_LARGE_FILES = "overlay-python-large-files"
    OVERLAY_TYPESCRIPT = "overlay-typescript"
    OVERLAY_MANIFESTS = "overlay-manifests"
    OVERLAY_CARGO_MANIFESTS = "overlay-cargo-manifests"
    OVERLAY_COMMITS = "overlay-commits"


# `server` holds every workspace package no other group names, so a new crate is
# tested without an edit here. The `election` test group runs `rift`'s server and
# proxy suites one at a time, which leaves the job's other test threads idle;
# `rift-index` runs on them.
GROUP_PACKAGES: dict[TestGroup, tuple[str, ...]] = {
    TestGroup.MCP: ("rift-mcp",),
    TestGroup.ANALYSIS: ("rift-analysis", "rift-syntax", "rift-search", "rift-ranking"),
    TestGroup.CLI: ("rift", "rift-index"),
}

# The comparisons of an index laid over another one with a whole build take more than
# twice the time of the other tests of `server` together. Eight groups share them, two
# with the edits of manifests, one with the reads after a commit, and five with the
# others by language, so that no group runs all of them. Of the edits of manifests,
# `overlay-cargo-manifests` has those of Cargo and `overlay-manifests` the others. Rust
# and Angular have two of the five: `overlay-rust-angular-checkouts` has the reads of
# both checkouts and of the whole builds, and `overlay-rust-angular` what the other
# seven leave, above all the store the checkouts share. Python has two as well,
# `overlay-python-large-files` with the trees of the large files. `server` runs what
# `OVERLAY_TESTS` leaves out, so a test added or renamed there still runs in exactly one
# of the nine.
OVERLAY_PACKAGE = "rift-server"
OVERLAY_TESTS = f"package(={OVERLAY_PACKAGE}) and test(/^overlay_comparison::/)"
MANIFEST_TESTS = "test(/^overlay_comparison::manifests::/)"
CARGO_TESTS = "test(/cargo/)"
COMMIT_TESTS = "test(/^overlay_comparison::commits::/)"
LANGUAGE_TESTS = f"{OVERLAY_TESTS} and not {MANIFEST_TESTS} and not {COMMIT_TESTS}"
# The trees of the large files and of the rows that read alike are Python, and the
# exports of a function are TypeScript.
LARGE_FILE_TESTS = "test(/large_files/)"
PYTHON_TESTS = "test(/python|large_files|rows_that_read_alike/)"
TYPESCRIPT_TESTS = "test(/typescript|every_export/)"
RUST_ANGULAR_TESTS = (
    f"{LANGUAGE_TESTS} and not {PYTHON_TESTS} and not {TYPESCRIPT_TESTS}"
)
CHECKOUT_TESTS = "test(/::(rust|angular)_checkouts_|::a_whole_build_/)"
OVERLAY_FILTERS: dict[TestGroup, str] = {
    TestGroup.OVERLAY_RUST_ANGULAR: f"{RUST_ANGULAR_TESTS} and not {CHECKOUT_TESTS}",
    TestGroup.OVERLAY_RUST_ANGULAR_CHECKOUTS: f"{RUST_ANGULAR_TESTS} and {CHECKOUT_TESTS}",
    TestGroup.OVERLAY_PYTHON: f"{LANGUAGE_TESTS} and {PYTHON_TESTS} and not {LARGE_FILE_TESTS}",
    TestGroup.OVERLAY_PYTHON_LARGE_FILES: f"{LANGUAGE_TESTS} and {LARGE_FILE_TESTS}",
    TestGroup.OVERLAY_TYPESCRIPT: f"{LANGUAGE_TESTS} and {TYPESCRIPT_TESTS} and not {PYTHON_TESTS}",
    TestGroup.OVERLAY_MANIFESTS: f"{OVERLAY_TESTS} and {MANIFEST_TESTS} and not {CARGO_TESTS}",
    TestGroup.OVERLAY_CARGO_MANIFESTS: f"{OVERLAY_TESTS} and {MANIFEST_TESTS} and {CARGO_TESTS}",
    TestGroup.OVERLAY_COMMITS: f"{OVERLAY_TESTS} and {COMMIT_TESTS}",
}

# The tests that build or parse a tree from nothing after each edit take two thirds of the
# time of the packages of `analysis`. They are told apart by their module alone, so a test
# added to one of these modules, or a module added below them, runs in one of the two
# groups without an edit here: `analysis-modules` has the modules below `CAPTURED_TESTS`,
# `analysis-edits` the tests of that module itself and `HELD_TREE_TESTS`, and `analysis`
# every other test.
CAPTURED_TESTS = "package(=rift-analysis) and test(/^semantic::captured::tests::/)"
CAPTURED_MODULES = r"test(/^semantic::captured::tests::\w+::/)"
HELD_TREE_TESTS = "package(=rift-syntax) and test(/^held_tree::/)"
ANALYSIS_FILTERS: dict[TestGroup, str] = {
    TestGroup.ANALYSIS_EDITS: f"({CAPTURED_TESTS} and not {CAPTURED_MODULES}) or ({HELD_TREE_TESTS})",
    TestGroup.ANALYSIS_MODULES: f"{CAPTURED_TESTS} and {CAPTURED_MODULES}",
}

# Many tests of `mcp` start whole servers, and together they come close to the time limit of
# one group. `mcp-integration` has the integration tests of the package, whichever test
# program holds them, `mcp-worktrees` the modules below `src` that serve linked worktrees or
# follow them, and `mcp` every other test.
MCP_PACKAGE = "rift-mcp"
WORKTREE_MODULES = "test(/^(repository_http|context_selection|worktree_activity|peers|checkout_watch)::/)"
MCP_FILTERS: dict[TestGroup, str] = {
    TestGroup.MCP_WORKTREES: f"package(={MCP_PACKAGE}) and not kind(test) and {WORKTREE_MODULES}",
    TestGroup.MCP_INTEGRATION: f"package(={MCP_PACKAGE}) and kind(test)",
}

# The election group runs server and proxy tests one at a time. Divide those tests
# among three runs and give each run work for the other threads. The comparisons of
# proxy output run with the rest of `cli`.
CLI_INTEGRATION = "package(=rift) and kind(test)"
PROXY_TESTS = "test(/^mcp_proxy::/) and not test(/^mcp_proxy::both_proxies_/)"
SERVER_TESTS = "test(/^(server_cli|logs_cli|end_to_end)::/)"
CLI_FILTERS: dict[TestGroup, str] = {
    TestGroup.CLI_PROXY: (
        f"({CLI_INTEGRATION} and {PROXY_TESTS}) or "
        "(package(=rift-index) and kind(test))"
    ),
    TestGroup.CLI_SERVER: (
        f"({CLI_INTEGRATION} and {SERVER_TESTS}) or "
        "(package(=rift-index) and not kind(test) and test(/^workspace::/))"
    ),
}

# The packages of each group that runs a part of their tests, and the filter of every
# group that shares a package with another one.
PART_PACKAGES: dict[TestGroup, tuple[str, ...]] = {
    TestGroup.CLI_PROXY: ("rift", "rift-index"),
    TestGroup.CLI_SERVER: ("rift", "rift-index"),
    TestGroup.MCP_WORKTREES: (MCP_PACKAGE,),
    TestGroup.MCP_INTEGRATION: (MCP_PACKAGE,),
    TestGroup.ANALYSIS_EDITS: ("rift-analysis", "rift-syntax"),
    TestGroup.ANALYSIS_MODULES: ("rift-analysis",),
} | {group: (OVERLAY_PACKAGE,) for group in OVERLAY_FILTERS}
SHARED_FILTERS: dict[TestGroup, str] = {
    TestGroup.MCP: f"not ({' or '.join(f'({tests})' for tests in MCP_FILTERS.values())})",
    **MCP_FILTERS,
    TestGroup.CLI: f"not ({' or '.join(f'({tests})' for tests in CLI_FILTERS.values())})",
    **CLI_FILTERS,
    TestGroup.ANALYSIS: f"not (({CAPTURED_TESTS}) or ({HELD_TREE_TESTS}))",
    **ANALYSIS_FILTERS,
    TestGroup.SERVER: f"not ({OVERLAY_TESTS})",
    **OVERLAY_FILTERS,
}


class TestJob(StrEnum):
    """One CI test job. It builds the packages of its groups once and runs the groups."""

    MCP = "mcp"
    ANALYSIS = "analysis"
    CLI = "cli"
    SERVER = "server"
    OVERLAY_RUST_ANGULAR = "overlay-rust-angular"
    OVERLAY_PYTHON_TYPESCRIPT = "overlay-python-typescript"
    OVERLAY_MANIFESTS = "overlay-manifests"


# The groups each job runs, one after another. A group has the time limit of its profile
# to itself, so a job whose tests outgrow the limit gets a further group, not a further job:
# the jobs of a run share the runners of the plan.
JOB_GROUPS: dict[TestJob, tuple[TestGroup, ...]] = {
    TestJob.MCP: (
        TestGroup.MCP,
        TestGroup.MCP_WORKTREES,
        TestGroup.MCP_INTEGRATION,
    ),
    TestJob.ANALYSIS: (
        TestGroup.ANALYSIS,
        TestGroup.ANALYSIS_EDITS,
        TestGroup.ANALYSIS_MODULES,
    ),
    TestJob.CLI: (TestGroup.CLI, TestGroup.CLI_PROXY, TestGroup.CLI_SERVER),
    TestJob.SERVER: (TestGroup.SERVER,),
    TestJob.OVERLAY_RUST_ANGULAR: (
        TestGroup.OVERLAY_RUST_ANGULAR,
        TestGroup.OVERLAY_RUST_ANGULAR_CHECKOUTS,
    ),
    TestJob.OVERLAY_PYTHON_TYPESCRIPT: (
        TestGroup.OVERLAY_PYTHON,
        TestGroup.OVERLAY_PYTHON_LARGE_FILES,
        TestGroup.OVERLAY_TYPESCRIPT,
    ),
    TestJob.OVERLAY_MANIFESTS: (
        TestGroup.OVERLAY_MANIFESTS,
        TestGroup.OVERLAY_CARGO_MANIFESTS,
        TestGroup.OVERLAY_COMMITS,
    ),
}


def group_packages(group: TestGroup, workspace: Sequence[str]) -> list[str]:
    """The packages `group` holds among the `workspace` package names.

    >>> workspace = ["rift", "rift-analysis", "rift-index", "rift-mcp", "rift-ranking", "rift-search", "rift-server", "rift-syntax", "xtask"]
    >>> [group_packages(group, workspace) for group in TestGroup]
    [['rift-mcp'], ['rift-mcp'], ['rift-mcp'], ['rift-analysis', 'rift-syntax', 'rift-search', 'rift-ranking'], ['rift-analysis', 'rift-syntax'], ['rift-analysis'], ['rift', 'rift-index'], ['rift', 'rift-index'], ['rift', 'rift-index'], ['rift-server', 'xtask'], ['rift-server'], ['rift-server'], ['rift-server'], ['rift-server'], ['rift-server'], ['rift-server'], ['rift-server'], ['rift-server']]
    >>> group_packages(TestGroup.CLI, ["rift-mcp"])
    Traceback (most recent call last):
    ...
    ValueError: test groups name packages outside the workspace: rift, rift-analysis, rift-index, rift-ranking, rift-search, rift-server, rift-syntax
    """
    named = [package for packages in GROUP_PACKAGES.values() for package in packages]
    unknown = sorted({*named, OVERLAY_PACKAGE} - set(workspace))
    if unknown:
        raise ValueError(
            f"test groups name packages outside the workspace: {', '.join(unknown)}"
        )
    if group is TestGroup.SERVER:
        return sorted(set(workspace) - set(named))
    return list(PART_PACKAGES.get(group) or GROUP_PACKAGES[group])


def group_filter(group: TestGroup) -> list[str]:
    """The nextest arguments that select `group`'s tests among those of its packages.

    >>> group_filter(TestGroup.CLI_PROXY) == ["-E", CLI_FILTERS[TestGroup.CLI_PROXY]]
    True
    >>> group_filter(TestGroup.SERVER) == ["-E", f"not ({OVERLAY_TESTS})"]
    True
    """
    if group in SHARED_FILTERS:
        return ["-E", SHARED_FILTERS[group]]
    return []


def package_selection(groups: Sequence[TestGroup]) -> list[str]:
    """The arguments that build every target and feature of the packages of `groups`."""
    metadata = json.loads(
        CargoCommand(
            "metadata", "--no-deps", "--format-version", "1", "--locked"
        ).output()
    )
    workspace = [package["name"] for package in metadata["packages"]]
    packages = dict.fromkeys(
        package for group in groups for package in group_packages(group, workspace)
    )
    selection = [argument for package in packages for argument in ("-p", package)]
    return [*selection, "--all-targets", "--all-features", "--locked"]


def group_selection(
    group: TestGroup, built: Sequence[TestGroup] | None = None
) -> list[str]:
    """The arguments that build packages, every target and feature, and run `group`'s tests.

    They build the packages of the groups in `built`, else those of `group`. The groups of
    a job name the same packages, so Cargo builds in the first run what all of them need.
    """
    return [*package_selection(built or (group,)), *group_filter(group)]


def job_unit(job: TestJob, lcov: Path | None) -> None:
    """Run the unit tests of each of `job`'s groups from one build, as `groups_unit` does."""
    groups_unit((JOB_GROUPS[job],), lcov)


def groups_unit(
    jobs: Sequence[Sequence[TestGroup]], lcov: Path | None, *, report: bool = True
) -> None:
    """Run each job's groups in order and raise the first failure after the last group.

    Each job reuses its own build selection. With `lcov` the tests run under coverage,
    and once every group passed one report of all of them goes there if requested.
    """
    if lcov is not None:
        coverage_clean()
    failures: dict[TestGroup, Exception] = {}
    for groups in jobs:
        for group in groups:
            print(f"test group {group}", flush=True)
            try:
                group_run(group, groups, coverage=lcov is not None)
            except Exception as failure:  # noqa: BLE001 - raised after the last group.
                print(f"test group {group} failed: {failure}", flush=True)
                failures[group] = failure
    if failures:
        print(f"failed test groups: {', '.join(failures)}", flush=True)
        raise next(iter(failures.values()))
    if lcov is None or not report:
        return
    coverage_report(
        [
            "--ignore-filename-regex",
            GENERATED_CLIENT,
            "--lcov",
            "--output-path",
            str(lcov),
        ]
    )


def group_run(group: TestGroup, built: Sequence[TestGroup], *, coverage: bool) -> None:
    """Run `group`'s unit tests and keep their results as `<group>.junit.xml`.

    Nextest writes each run's results to one path of the profile, where the next group of
    the job would replace them. The build writes Cargo's timing report, which CI keeps
    with the test results.
    """
    profile = os.environ.get("NEXTEST_PROFILE", "ci")
    written = output_directory() / "nextest" / profile / "junit.xml"
    kept = written.with_name(f"{group}.junit.xml")
    for earlier in (written, kept):
        earlier.unlink(missing_ok=True)
    run = [
        *group_selection(group, built),
        "--timings",
        "--profile",
        profile,
        "--no-tests",
        "fail",
    ]
    command = (
        coverage_command("nextest", "--no-report", *run)
        if coverage
        else CargoCommand("nextest", "run", *run)
    )
    try:
        nextest_run.run(command)
    finally:
        if written.is_file():
            written.replace(kept)


def group_live(group: TestGroup, *, coverage: bool) -> None:
    """Run the live suites of `group`'s packages from the build its unit tests used.

    No filter divides them: the group that has the name of a job runs those of the others too.
    `coverage` names the instrumented build `groups_unit` made with a report path, so
    no test binary compiles twice; that report is written before these suites
    run, so they add no coverage.
    """
    run = [*package_selection((group,)), "--profile", "live", "--no-tests", "fail"]
    command = (
        coverage_command("nextest", "--no-report", *run)
        if coverage
        else CargoCommand("nextest", "run", *run)
    )
    nextest_run.run(command.with_env(RIFT_ENGINE_LIVE="1"))


def coverage_merge(output: Path, reports: Sequence[Path]) -> None:
    """Merge `reports` per line into `output` and enforce the line coverage floor.

    The floor reads the merged report's lines, the `DA:` records Codecov counts.
    """
    CargoCommand(
        "xtask",
        "coverage-merge",
        "--output",
        str(output),
        "--floor",
        COVERAGE_FLOOR,
        *map(str, reports),
    ).run()


def live() -> None:
    """Runs the live suites, which drive real language engines.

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
        ).with_env(RIFT_ENGINE_LIVE="1")
    )


def corpus(name: TestCorpusName, test_name: str | None, archive: Path | None) -> None:
    """Run a repository's corpus suite or the index floor tests."""
    if name == "index":
        index_corpus(test_name, archive)
        return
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
    command = coverage_command(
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


def index_corpus(test_name: str | None, archive: Path | None) -> None:
    """Run the rift-index floor tests on their pinned source trees."""
    if archive is not None:
        raise ValueError("the index corpus requires a local rift-index test build")
    command = CargoCommand(
        "nextest",
        "run",
        "--profile",
        "corpus",
        "--no-tests",
        "fail",
        "--run-ignored",
        "all",
        "--locked",
        "-p",
        "rift-index",
        "--test",
        "it",
        "--cargo-profile",
        "corpus",
        "-E",
        "package(=rift-index) & binary(=it) & test(/^corpus_/)",
    ).with_env(
        **{
            f"RIFT_CORPUS_{name.upper()}": str(pin.sync())
            for name, pin in index_pins().items()
        }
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
        nextest_run.run(coverage_command("nextest", "--no-report", *arguments[1:]))
        return
    if arguments and arguments[0] == "archive":
        run_cargo_build(arguments[1:], cargo_arguments=("nextest", "archive"))
    elif arguments and arguments[0] == "run":
        nextest_run.run(CargoCommand("nextest", *arguments))
    else:
        CargoCommand("nextest", *arguments).run()
