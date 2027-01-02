"""Every test runs in exactly one test group, and every platform runs every group in one job."""

from __future__ import annotations

import os
import re
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

import tree_sitter_rust
from tree_sitter import Language, Node, Parser
from typer.testing import CliRunner

from rift_dev import cli, rust_source, suites
from rift_dev.commands import REPOSITORY, CargoCommand, CommandFailed
from rift_dev.suites import JOB_GROUPS, TestGroup, TestJob

WORKFLOW = REPOSITORY / ".github/workflows/ci.yml"
LOAD_WORKFLOW = REPOSITORY / ".github/workflows/load-test.yml"
# The groups that share the tests of each package more than one of them holds.
OVERLAY_GROUPS = (TestGroup.SERVER, *suites.OVERLAY_FILTERS)
ANALYSIS_GROUPS = (TestGroup.ANALYSIS, *suites.ANALYSIS_FILTERS)
MCP_GROUPS = (TestGroup.MCP, *suites.MCP_FILTERS)
SHARING_GROUPS = {
    "rift": JOB_GROUPS[TestJob.CLI],
    "rift-index": JOB_GROUPS[TestJob.CLI],
    suites.MCP_PACKAGE: MCP_GROUPS,
    suites.OVERLAY_PACKAGE: OVERLAY_GROUPS,
    "rift-analysis": ANALYSIS_GROUPS,
    "rift-syntax": (TestGroup.ANALYSIS, TestGroup.ANALYSIS_EDITS),
}

# The groups of the comparisons by the language their names say.
RUST_ANGULAR_GROUPS = (
    TestGroup.OVERLAY_RUST_ANGULAR,
    TestGroup.OVERLAY_RUST_ANGULAR_CHECKOUTS,
)
COMPARISON_GROUPS = {
    "rust": RUST_ANGULAR_GROUPS,
    "angular": RUST_ANGULAR_GROUPS,
    "python": (TestGroup.OVERLAY_PYTHON, TestGroup.OVERLAY_PYTHON_LARGE_FILES),
    "large_files": (TestGroup.OVERLAY_PYTHON_LARGE_FILES,),
    "typescript": (TestGroup.OVERLAY_TYPESCRIPT,),
}


def workspace_packages() -> list[str]:
    """The package names of the manifests the workspace holds."""
    manifests = [
        *REPOSITORY.glob("crates/*/Cargo.toml"),
        REPOSITORY / "xtask/Cargo.toml",
    ]
    return [
        tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]["name"]
        for manifest in manifests
        if manifest.is_file()
    ]


def shared_package_tests(package: str) -> list[tuple[str, str]]:
    """The tests the sources of `package` declare, each under its file's module.

    With each comes the kind of its test program, `lib` or `test`.

    A name leaves out the modules declared inside a file, which no filter reads. A test
    `in_parts!` declares is there once for each of its parts.
    """
    crate = REPOSITORY / "crates" / package
    names = []
    for path in sorted([*crate.glob("src/**/*.rs"), *crate.glob("tests/**/*.rs")]):
        source = path.read_text(encoding="utf-8")
        folder, *modules = path.relative_to(crate).with_suffix("").parts
        kind = "test" if folder == "tests" else "lib"
        module = "::".join(modules)
        tests = re.findall(
            r"^ *#\[(?:tokio::)?test\b.*\]\n(?: *#\[.*\]\n)* *(?:async )?fn (\w+)",
            source,
            re.MULTILINE,
        )
        for block in re.findall(
            r"^in_parts! \{\n(.*?)^\}", source, re.MULTILINE | re.DOTALL
        ):
            for comparison, parts in re.findall(
                r"(\w+):\s*\w+\(&\w+\) in ([\w\s]+);", block
            ):
                tests += [f"{comparison}::{part}" for part in parts.split()]
        names += [(kind, f"{module}::{test}") for test in tests]
    return names


def declared_tests(path: Path) -> set[str]:
    """Exact Rust test names, including inline modules and platform-specific tests."""
    parser = Parser(Language(tree_sitter_rust.language()))

    def names(scope: Node, prefix: str) -> set[str]:
        tests = set()
        marked = False
        for item in scope.named_children:
            if item.type in rust_source.COMMENT_TYPES:
                continue
            if item.type == "attribute_item":
                marked |= bool(
                    re.fullmatch(rb"#\[(?:tokio::)?test\b.*\]", item.text or b"")
                )
                continue
            name = item.child_by_field_name("name")
            if name and name.text:
                full = prefix + name.text.decode()
                if marked and item.type == "function_item":
                    tests.add(full)
                if item.type == "mod_item" and (
                    body := item.child_by_field_name("body")
                ):
                    tests.update(names(body, full + "::"))
            marked = False
        return tests

    return names(parser.parse(path.read_bytes()).root_node, "")


def runs(group: TestGroup, package: str, test: str, kind: str = "lib") -> bool:
    """Whether the nextest filter of `group` selects `test` of the shared `package`.

    `kind` is the kind of the test program that holds the test.
    """
    _, expression = suites.group_filter(group)
    condition = re.sub(
        r"package\(=([\w-]+)\)",
        lambda named: str(named[1] == package),
        expression,
    )
    condition = re.sub(
        r"test\(/(.*?)/\)",
        lambda pattern: str(re.search(pattern[1], test) is not None),
        condition,
    )
    condition = re.sub(r"kind\((\w+)\)", lambda named: str(named[1] == kind), condition)
    if not re.fullmatch(r"(?:True|False|and|or|not|[ ()])+", condition):
        raise ValueError(
            f"the filter holds more than packages, kinds, and tests: {condition}"
        )
    return bool(eval(condition))


class TestGroupTests(unittest.TestCase):
    def test_every_package_is_in_one_group_or_shared_by_filters(self) -> None:
        for package in workspace_packages():
            holders = {
                group: suites.group_filter(group)
                for group in TestGroup
                if package in suites.group_packages(group, workspace_packages())
            }
            with self.subTest(package=package):
                if package in SHARING_GROUPS:
                    self.assertEqual(
                        holders,
                        {
                            group: ["-E", suites.SHARED_FILTERS[group]]
                            for group in SHARING_GROUPS[package]
                        },
                    )
                else:
                    self.assertEqual(len(holders), 1)

    def test_only_the_shared_packages_are_filtered(self) -> None:
        sharing = {group for groups in SHARING_GROUPS.values() for group in groups}
        self.assertEqual(sharing, set(suites.SHARED_FILTERS))
        for group in TestGroup:
            if group not in sharing:
                self.assertEqual(suites.group_filter(group), [], group)
                continue
            held = suites.group_packages(group, workspace_packages())
            for package in workspace_packages():
                # A group that runs a part of the tests selects none of another package.
                if group in suites.PART_PACKAGES and package not in held:
                    self.assertFalse(runs(group, package, "held_tree::a_test"), group)
                # A package no other group shares runs whole.
                if package in held and package not in SHARING_GROUPS:
                    self.assertTrue(runs(group, package, "held_tree::a_test"), group)

    def test_every_test_of_a_shared_package_runs_in_one_group(self) -> None:
        for package, groups in SHARING_GROUPS.items():
            held = {group: 0 for group in groups}
            for kind, test in shared_package_tests(package):
                holders = [
                    group for group in groups if runs(group, package, test, kind)
                ]
                with self.subTest(package=package, test=test):
                    self.assertEqual(len(holders), 1, holders)
                for group in holders:
                    held[group] += 1
            for group, count in held.items():
                with self.subTest(package=package, group=group):
                    self.assertGreater(count, 0)

    def test_a_comparison_runs_in_a_group_of_its_language(self) -> None:
        package = suites.OVERLAY_PACKAGE
        for kind, test in shared_package_tests(package):
            if any(
                runs(group, package, test, kind)
                for group in (
                    TestGroup.SERVER,
                    TestGroup.OVERLAY_MANIFESTS,
                    TestGroup.OVERLAY_CARGO_MANIFESTS,
                    TestGroup.OVERLAY_COMMITS,
                )
            ):
                continue
            for language, groups in COMPARISON_GROUPS.items():
                if language in test:
                    with self.subTest(test=test):
                        held = [runs(group, package, test, kind) for group in groups]
                        self.assertIn(True, held, groups)

    def test_a_test_added_to_an_edit_module_runs_in_the_group_of_the_module(
        self,
    ) -> None:
        for package, test, holder in (
            (
                "rift-analysis",
                "semantic::captured::tests::a_test",
                TestGroup.ANALYSIS_EDITS,
            ),
            (
                "rift-analysis",
                "semantic::captured::tests::a_module::a_test",
                TestGroup.ANALYSIS_MODULES,
            ),
            (
                "rift-analysis",
                "semantic::captured::tests::a_module::below::a_test",
                TestGroup.ANALYSIS_MODULES,
            ),
            ("rift-analysis", "semantic::owners::tests::a_test", TestGroup.ANALYSIS),
            ("rift-syntax", "held_tree::tests::a_test", TestGroup.ANALYSIS_EDITS),
            (
                "rift-syntax",
                "held_tree::tests::a_module::a_test",
                TestGroup.ANALYSIS_EDITS,
            ),
            ("rift-syntax", "document::tests::a_test", TestGroup.ANALYSIS),
        ):
            with self.subTest(test=test):
                holders = [
                    group for group in ANALYSIS_GROUPS if runs(group, package, test)
                ]
                self.assertEqual(holders, [holder])

    def test_a_test_of_mcp_runs_in_the_group_of_its_program_and_module(self) -> None:
        for kind, test, holder in (
            ("test", "a_module::a_test", TestGroup.MCP_INTEGRATION),
            ("test", "a_test_of_its_own_program", TestGroup.MCP_INTEGRATION),
            ("test", "repository_http::a_test", TestGroup.MCP_INTEGRATION),
            ("lib", "repository_http::tests::a_test", TestGroup.MCP_WORKTREES),
            ("lib", "server::tests::a_test", TestGroup.MCP),
        ):
            with self.subTest(kind=kind, test=test):
                holders = [
                    group
                    for group in MCP_GROUPS
                    if runs(group, suites.MCP_PACKAGE, test, kind)
                ]
                self.assertEqual(holders, [holder])

    def test_cli_shares_the_serial_election_tests_across_runs(self) -> None:
        self.assertEqual(
            list(JOB_GROUPS[TestJob.CLI]), ["cli", "cli-proxy", "cli-server"]
        )
        for package, kind, test, holder in (
            ("rift", "test", "mcp_proxy::a_test", "cli-proxy"),
            ("rift", "test", "mcp_proxy::both_proxies_write_text", "cli"),
            ("rift", "test", "index_cli::a_test", "cli"),
            ("rift-index", "test", "workspace::a_test", "cli-proxy"),
            ("rift", "test", "server_cli::a_test", "cli-server"),
            ("rift", "test", "logs_cli::a_test", "cli-server"),
            ("rift", "test", "end_to_end::a_test", "cli-server"),
            ("rift-index", "lib", "workspace::tests::a_test", "cli-server"),
            ("rift-index", "lib", "revision::tests::a_test", "cli"),
        ):
            with self.subTest(package=package, test=test):
                holders = [
                    group
                    for group in JOB_GROUPS[TestJob.CLI]
                    if runs(group, package, test, kind)
                ]
                self.assertEqual(holders, [holder])

    def test_every_group_runs_in_one_job(self) -> None:
        self.assertEqual(list(JOB_GROUPS), list(TestJob))
        self.assertEqual(
            [group for groups in JOB_GROUPS.values() for group in groups],
            list(TestGroup),
        )

    def test_the_groups_of_one_job_select_their_own_tests_from_its_packages(
        self,
    ) -> None:
        # Each of these runs names the packages of all groups of the job.
        workspace = workspace_packages()
        for job, groups in JOB_GROUPS.items():
            if len(groups) == 1:
                continue
            held = {
                group: set(suites.group_packages(group, workspace)) for group in groups
            }
            for group in groups:
                with self.subTest(job=job, group=group):
                    self.assertIn(group, suites.SHARED_FILTERS)
                    if group not in suites.PART_PACKAGES:
                        self.assertEqual(held[group], set().union(*held.values()))

    def test_workflows_select_declared_rust_tests(self) -> None:
        crate = REPOSITORY / "crates/rift"
        for path in WORKFLOW.parent.glob("*.y*ml"):
            workflow = path.read_text(encoding="utf-8")
            repository = None
            for line in workflow.splitlines():
                if selected := re.fullmatch(r" +(?:- )?repository: (\w+)", line):
                    repository = selected[1]
                if named := re.fullmatch(r" +(?:- )?test: (.+)", line):
                    test = named[1].strip("'\"")
                    with self.subTest(workflow=path.name, test=test):
                        self.assertIsNotNone(repository)
                        self.assertIn(
                            test,
                            declared_tests(crate / f"tests/corpus_{repository}.rs"),
                        )
            for test in re.findall(r"test\(=([:\w]+)\)", workflow):
                module, name = test.split("::", 1)
                with self.subTest(workflow=path.name, test=test):
                    self.assertIn(name, declared_tests(crate / f"src/{module}.rs"))

    def test_load_runs_the_timed_cases_on_both_builds(self) -> None:
        workflow = LOAD_WORKFLOW.read_text(encoding="utf-8")
        matrix = workflow.split("\n  corpus:\n", 1)[1].split("\n    runs-on:", 1)[0]
        paired = matrix.split("\n        include:", 1)[0]
        self.assertIn("mode: [release, coverage]", paired)
        self.assertCountEqual(
            re.findall(r"^ +test: (\w+)$", paired, re.MULTILINE),
            [
                "test_bun_stop",
                "test_bun_workspace",
                "test_nextjs_churn",
                "test_nextjs_corpus",
                "test_fastapi_corpus",
            ],
        )

    def test_the_workflows_run_every_job_on_every_platform(self) -> None:
        # `ci` holds a matrix per platform, `load-test` one for its two platforms.
        for path, count in ((WORKFLOW, 2), (LOAD_WORKFLOW, 1)):
            workflow = path.read_text(encoding="utf-8")
            matrices = re.findall(r"^ +job: \[(.*)\]$", workflow, re.MULTILINE)
            with self.subTest(workflow=path.name):
                self.assertEqual(len(matrices), count)
                for matrix in matrices:
                    self.assertEqual(matrix.split(", "), [job.value for job in TestJob])

    def test_the_jobs_of_comparisons_skip_the_live_suites(self) -> None:
        workflow = WORKFLOW.read_text(encoding="utf-8")
        conditions = re.findall(
            r"matrix\.job != '([\w-]+)' && !startsWith\(matrix\.job, '([\w-]+)'\)",
            workflow,
        )
        self.assertEqual(len(conditions), 2)
        for skipped, prefix in conditions:
            compared = [job for job in TestJob if job.startswith(prefix)]
            self.assertEqual(
                [group for job in compared for group in JOB_GROUPS[job]],
                list(suites.OVERLAY_FILTERS),
            )
            for job in TestJob:
                # `test group-live` receives the name of the job, and the group of that name
                # has the packages of every group of the job.
                if job != skipped and job not in compared:
                    self.assertIn(TestGroup(job), JOB_GROUPS[job])
                    workspace = workspace_packages()
                    self.assertEqual(
                        set(suites.group_packages(TestGroup(job), workspace)),
                        {
                            package
                            for group in JOB_GROUPS[job]
                            for package in suites.group_packages(group, workspace)
                        },
                    )

    def test_the_coverage_job_uploads_the_results_of_every_group(self) -> None:
        workflow = WORKFLOW.read_text(encoding="utf-8")
        reports = re.findall(r"target/unit-linux-([\w-]+)\.junit\.xml", workflow)
        self.assertEqual(reports, [group.value for group in TestGroup])

    def test_unit_uses_each_ci_job_selection_and_reports_once(self) -> None:
        for options in ([], ["--report"], ["--no-report"]):
            with (
                self.subTest(options=options),
                patch("rift_dev.suites.coverage_clean") as clean,
                patch("rift_dev.suites.coverage_report") as report,
                patch("rift_dev.suites.coverage_merge") as merge,
                patch("rift_dev.suites.group_selection") as selection,
                patch("rift_dev.nextest_run.run") as run,
                patch.dict(os.environ, {"NEXTEST_PROFILE": "ci"}),
                tempfile.TemporaryDirectory() as path,
                patch.dict(os.environ, {"RIFT_TEST_REPORT_DIRECTORY": path}),
            ):
                selection.return_value = []
                result = CliRunner().invoke(cli.app, ["test", "unit", *options])
                self.assertEqual(result.exit_code, 0, result.output)
                clean.assert_called_once_with()
                self.assertEqual(
                    [call.args for call in selection.call_args_list],
                    [
                        (group, groups)
                        for groups in JOB_GROUPS.values()
                        for group in groups
                    ],
                )
                for invocation in run.call_args_list:
                    arguments = invocation.args[0].arguments
                    self.assertEqual(
                        arguments[:3], ["llvm-cov", "nextest", "--no-report"]
                    )
                    self.assertEqual(
                        arguments[-4:], ["--profile", "ci", "--no-tests", "fail"]
                    )
                if "--no-report" in options:
                    report.assert_not_called()
                    merge.assert_not_called()
                else:
                    lcov = Path(path) / "lcov.info"
                    report.assert_called_once_with(
                        [
                            "--ignore-filename-regex",
                            suites.GENERATED_CLIENT,
                            "--lcov",
                            "--output-path",
                            str(lcov),
                        ]
                    )
                    merge.assert_called_once_with(lcov, [lcov])

    def test_unit_lists_failed_groups_and_still_runs_the_last_job(self) -> None:
        failing = (TestGroup.MCP, TestGroup.CLI_PROXY)
        ran: list[TestGroup] = []

        def run_group(
            group: TestGroup, _built: tuple[TestGroup, ...], *, coverage: bool
        ) -> None:
            self.assertTrue(coverage)
            ran.append(group)
            if group in failing:
                status = 100 if group is failing[0] else 101
                raise CommandFailed(
                    CargoCommand("nextest", "run"), status, "a test failed"
                )

        with (
            tempfile.TemporaryDirectory() as path,
            patch.dict(os.environ, {"RIFT_TEST_REPORT_DIRECTORY": path}),
            patch("rift_dev.suites.coverage_clean"),
            patch("rift_dev.suites.group_run", side_effect=run_group),
            patch("rift_dev.suites.coverage_report") as report,
            patch("rift_dev.suites.coverage_merge") as merge,
            patch("rift_dev.nextest_run.run"),
        ):
            result = CliRunner().invoke(
                cli.app, ["test", "unit"], standalone_mode=False
            )
        self.assertIsInstance(result.exception, CommandFailed)
        assert isinstance(result.exception, CommandFailed)
        self.assertEqual(result.exception.status, 100)
        self.assertIn("failed test groups: mcp, cli-proxy", result.output)
        self.assertEqual(
            ran, [group for groups in JOB_GROUPS.values() for group in groups]
        )
        report.assert_not_called()
        merge.assert_not_called()

    def run_analysis_job(self, failing: TestGroup | None, repository: Path) -> int:
        """Run the `analysis` job with runs that write their group's name as results.

        The run of `failing` fails, and the failure has to reach the caller of the job.
        Returns how many coverage reports the job wrote.
        """
        results = repository / "target/nextest/ci/junit.xml"
        results.parent.mkdir(parents=True)
        ran: list[TestGroup] = []

        def selection(group: TestGroup, built: tuple[TestGroup, ...]) -> list[str]:
            self.assertEqual(built, ANALYSIS_GROUPS)
            ran.append(group)
            return []

        def run(command: CargoCommand) -> None:
            results.write_text(ran[-1], encoding="utf-8")
            if ran[-1] == failing:
                raise CommandFailed(command, 100, "a test failed")

        with (
            patch.dict(os.environ, {"NEXTEST_PROFILE": "ci"}),
            patch(
                "rift_dev.suites.output_directory", return_value=repository / "target"
            ),
            patch("rift_dev.suites.group_selection", side_effect=selection),
            patch("rift_dev.suites.coverage_clean"),
            patch("rift_dev.suites.coverage_report") as report,
            patch("rift_dev.nextest_run.run", side_effect=run),
        ):
            if failing is None:
                suites.job_unit(TestJob.ANALYSIS, Path("target/analysis.lcov"))
            else:
                with self.assertRaises(CommandFailed):
                    suites.job_unit(TestJob.ANALYSIS, Path("target/analysis.lcov"))
        self.assertEqual(tuple(ran), ANALYSIS_GROUPS)
        return report.call_count

    def test_a_job_runs_every_group_and_keeps_their_results(self) -> None:
        for failing in (None, *ANALYSIS_GROUPS):
            with self.subTest(failing=failing), tempfile.TemporaryDirectory() as path:
                reports = self.run_analysis_job(failing, Path(path))
                self.assertEqual(reports, 1 if failing is None else 0)
                results = Path(path) / "target/nextest/ci"
                self.assertEqual(
                    {file.name: file.read_text("utf-8") for file in results.iterdir()},
                    {f"{group}.junit.xml": group.value for group in ANALYSIS_GROUPS},
                )


if __name__ == "__main__":
    unittest.main()
