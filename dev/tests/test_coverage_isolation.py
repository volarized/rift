"""Every coverage command builds, archives, cleans and reports in the coverage directory."""

from __future__ import annotations

import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from typer.testing import CliRunner

from rift_dev import cli, suites
from rift_dev.commands import CargoCommand

SHARED_BUILD_DIR = "/shared/cargo-build"


class CoverageIsolationTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.target = str(Path(temporary.name) / "llvm-cov-target")
        environment = patch.dict(
            os.environ,
            {
                "CARGO_BUILD_BUILD_DIR": SHARED_BUILD_DIR,
                "CARGO_LLVM_COV_TARGET_DIR": self.target,
            },
        )
        environment.start()
        self.addCleanup(environment.stop)
        self.commands: list[CargoCommand] = []
        for target in (
            "rift_dev.commands.CargoCommand.run",
            "rift_dev.nextest_run.run",
        ):
            recorder = patch(target, autospec=True, side_effect=self.commands.append)
            recorder.start()
            self.addCleanup(recorder.stop)
        merge = patch("rift_dev.suites.coverage_merge")
        merge.start()
        self.addCleanup(merge.stop)

    def assert_isolated(self, environment: dict[str, str] | None) -> None:
        assert environment is not None
        for name in (
            "CARGO_TARGET_DIR",
            "CARGO_LLVM_COV_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
        ):
            self.assertEqual(environment[name], self.target, name)

    def recorded(self) -> list[list[str]]:
        for command in self.commands:
            self.assert_isolated(command.environment())
        return [command.arguments[:2] for command in self.commands]

    def test_unit_cleans_runs_and_reports_in_the_coverage_directory(self) -> None:
        suites.unit()
        self.assertEqual(
            self.recorded(),
            [["llvm-cov", "clean"], ["llvm-cov", "nextest"], ["llvm-cov", "report"]],
        )
        self.assertEqual(
            self.commands[0].arguments, ["llvm-cov", "clean", "--workspace"]
        )

    def test_group_cleans_runs_and_reports_in_the_coverage_directory(self) -> None:
        with (
            patch("rift_dev.suites.group_selection", return_value=["-p", "rift-mcp"]),
            patch("rift_dev.suites.REPOSITORY", Path(self.target)),
        ):
            suites.groups_unit([suites.TestGroup.MCP], Path("target/mcp.lcov"))
        self.assertEqual(
            self.recorded(),
            [["llvm-cov", "clean"], ["llvm-cov", "nextest"], ["llvm-cov", "report"]],
        )

    def test_report_reads_the_coverage_directory(self) -> None:
        suites.coverage_report(["--lcov", "--output-path", "lcov.info"])
        self.assertEqual(self.recorded(), [["llvm-cov", "report"]])

    def test_clean_names_only_the_coverage_directory(self) -> None:
        suites.coverage_clean()
        self.assertEqual(self.recorded(), [["llvm-cov", "clean"]])
        environment = self.commands[0].environment()
        assert environment is not None
        self.assertNotIn(SHARED_BUILD_DIR, environment.values())
        self.assertTrue((Path(self.target) / "CACHEDIR.TAG").is_file())

    def test_archive_builds_in_the_coverage_directory(self) -> None:
        with patch("rift_dev.build_run.run") as build:
            result = CliRunner().invoke(
                cli.app, ["test", "archive", "--archive-file", "target/a.tar.zst"]
            )
        self.assertEqual(result.exit_code, 0, result.output)
        self.assertEqual(
            build.call_args.kwargs["cargo_arguments"], ("llvm-cov", "nextest-archive")
        )
        self.assert_isolated(build.call_args.kwargs["environment"])


if __name__ == "__main__":
    unittest.main()
