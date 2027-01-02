"""Build commands consume their own time limit and forward Cargo arguments."""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

from typer.testing import CliRunner

from rift_dev import build_run, cli


class BuildRunTests(unittest.TestCase):
    def test_build_cargo_timeout(self) -> None:
        for arguments, cargo_arguments, seconds in [
            (["--release", "--locked"], ["--release", "--locked"], 1800),
            (
                ["--cargo-timeout", "3600", "--release", "--package", "rift"],
                ["--release", "--package", "rift"],
                3600,
            ),
            (
                ["--release", "--cargo-timeout=3600", "--locked"],
                ["--release", "--locked"],
                3600,
            ),
            (
                ["--cargo-timeout=1800", "--cargo-timeout", "3600", "--release"],
                ["--release"],
                3600,
            ),
            (
                ["--cargo-timeout", "3600", "--", "--cargo-timeout=5"],
                ["--", "--cargo-timeout=5"],
                3600,
            ),
        ]:
            with (
                self.subTest(arguments=arguments),
                tempfile.TemporaryDirectory() as directory,
                patch.object(
                    build_run, "output_directory", return_value=Path(directory)
                ),
                patch.object(build_run, "CargoCommand") as cargo,
            ):
                cargo.return_value.with_timeout.return_value = cargo.return_value
                cargo.return_value.stream = AsyncMock()
                result = CliRunner().invoke(cli.app, ["build", *arguments])
                self.assertEqual(result.exit_code, 0, result.output)
                cargo.assert_called_once_with("build", *cargo_arguments)
                cargo.return_value.with_timeout.assert_called_once_with(seconds)
                cargo.return_value.stream.assert_awaited_once()

    def test_build_rejects_invalid_cargo_timeout(self) -> None:
        for seconds in ["0", "-1", "invalid"]:
            with (
                self.subTest(seconds=seconds),
                patch.object(build_run, "CargoCommand") as cargo,
            ):
                result = CliRunner().invoke(
                    cli.app, ["build", "--cargo-timeout", seconds]
                )
                self.assertEqual(result.exit_code, 2, result.output)
                cargo.assert_not_called()
