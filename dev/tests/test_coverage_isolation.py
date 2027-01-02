"""Every coverage command builds, archives, cleans and reports in the coverage directory."""

from __future__ import annotations

import json
import os
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from typer.testing import CliRunner

from rift_dev import cli, nextest_run, report_paths, suites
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
                "RIFT_TEST_REPORT_DIRECTORY": temporary.name,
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

    def test_default_reports_and_coverage_use_cargos_configured_target(self) -> None:
        target = Path(self.target).parent / "configured"
        with patch.object(
            CargoCommand,
            "output",
            return_value=json.dumps({"target_directory": str(target)}),
        ) as metadata:
            self.assertEqual(report_paths.output_directory({}), target)
            self.assertEqual(suites.coverage_directory({}), target / "llvm-cov-target")
        self.assertEqual(metadata.call_count, 2)

    def test_explicit_report_root_precedes_cargo_metadata(self) -> None:
        root = Path(self.target).parent
        with patch.object(CargoCommand, "output") as metadata:
            self.assertEqual(report_paths.output_directory(), root)
            environment = {"RIFT_TEST_REPORT_DIRECTORY": str(root)}
            self.assertEqual(
                suites.coverage_directory(environment), root / "llvm-cov-target"
            )
        metadata.assert_not_called()

    def test_default_corpus_reports_use_the_report_root(self) -> None:
        with patch("rift_dev.check_corpus.Corpus", autospec=True) as corpus:
            for case in ("workspace", "stop"):
                result = CliRunner().invoke(
                    cli.app,
                    ["corpus", "test", "bun", "--binary", "rift", "--case", case],
                )
                self.assertEqual(result.exit_code, 0, result.output)
                self.assertEqual(
                    corpus.call_args.args[2],
                    Path(self.target).parent
                    / f"test-results/corpus/bun/{case}/report.json",
                )

    def test_nextest_store_and_test_process_use_the_same_report_root(self) -> None:
        root = Path(self.target).parent / "résultats"
        directory = Path(self.target).parent
        discovered = b"""{
            "rust-suites": {
                "rift": {
                    "package-name": "rift",
                    "binary-id": "rift",
                    "binary-name": "it",
                    "testcases": {"example": {"filter-match": {"status": "matches"}}}
                }
            }
        }"""
        command = CargoCommand("nextest", "run")
        with (
            patch.dict(os.environ, {"OTEL_SDK_DISABLED": "false"}),
            patch.object(
                CargoCommand, "output_bytes", autospec=True, return_value=discovered
            ) as list_tests,
        ):
            nextest_run.prepare(command, directory, root)
        config = directory / "report-store.toml"
        self.assertEqual(
            tomllib.loads(config.read_text(encoding="utf-8")),
            {"store": {"dir": str(root / "nextest")}},
        )
        self.assertIn(f"rift-dev:{config}", list_tests.call_args.args[0].arguments)
        self.assertIn(f"rift-dev:{config}", command.arguments)
        self.assertEqual(command.overlay["RIFT_TEST_REPORT_DIRECTORY"], str(root))
        self.assertEqual(
            command.overlay["RIFT_TEST_NEXTEST_STORE_DIRECTORY"], str(root / "nextest")
        )

    def test_supplied_binary_gates_resolve_the_report_root_without_cargo(self) -> None:
        for runner in ("artifact", "agent", "coldstart"):
            with (
                self.subTest(runner=runner),
                patch.dict(os.environ, {"RIFT_TEST_REPORT_DIRECTORY": "", "PATH": ""}),
                patch("rift_dev.cli.candidate_binary", return_value=Path("rift")),
                patch.object(CargoCommand, "output") as metadata,
                patch(
                    f"rift_dev.check_{runner}.check_{runner}", new_callable=Mock
                ) as check,
                patch("rift_dev.cli.run_gate"),
            ):
                result = CliRunner().invoke(
                    cli.app, [runner, "--binary", "rift", "--version", "1.0"]
                )
                self.assertEqual(result.exit_code, 0, result.output)
                self.assertEqual(
                    check.call_args.args[1],
                    report_paths.REPOSITORY / f"target/integration/{runner}",
                )
                metadata.assert_not_called()

    def test_unit_cleans_runs_and_reports_in_the_coverage_directory(self) -> None:
        groups = [group for groups in suites.JOB_GROUPS.values() for group in groups]
        with patch("rift_dev.suites.group_selection", return_value=["-p", "rift-mcp"]):
            suites.unit()
        self.assertEqual(
            self.recorded(),
            [
                ["llvm-cov", "clean"],
                *[["llvm-cov", "nextest"] for _ in groups],
                ["llvm-cov", "report"],
            ],
        )
        self.assertEqual(
            self.commands[0].arguments, ["llvm-cov", "clean", "--workspace"]
        )

    def test_group_cleans_runs_and_reports_in_the_coverage_directory(self) -> None:
        with (
            patch("rift_dev.suites.group_selection", return_value=["-p", "rift-mcp"]),
            patch("rift_dev.suites.REPOSITORY", Path(self.target)),
        ):
            suites.groups_unit(((suites.TestGroup.MCP,),), Path("target/mcp.lcov"))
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
