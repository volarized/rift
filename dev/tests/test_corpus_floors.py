"""Check that the corpus runner supplies the pinned inputs and selects the floor cases."""

import re
import unittest
from pathlib import Path
from unittest.mock import patch

from typer.testing import CliRunner

from rift_dev import cli, corpus_cache


class CorpusFloorTests(unittest.TestCase):
    def test_index_corpus_supplies_every_pinned_checkout(self) -> None:
        required = set()
        for path in (corpus_cache.PINS.parents[3] / "rift-index/tests").glob(
            "corpus_*.rs"
        ):
            required.update(
                re.findall(r"RIFT_CORPUS_[A-Z0-9_]+", path.read_text("utf-8"))
            )
        assert required
        assert required == {
            f"RIFT_CORPUS_{name.upper()}" for name in corpus_cache.index_pins()
        }

        def checkout(pin: corpus_cache.CheckoutPin) -> Path:
            return Path("checkouts") / pin.commit

        with (
            patch.object(
                corpus_cache.CheckoutPin, "sync", autospec=True, side_effect=checkout
            ),
            patch("rift_dev.nextest_run.run") as run,
        ):
            result = CliRunner().invoke(cli.app, ["test", "corpus", "index"])
        assert result.exit_code == 0, result.output
        command = run.call_args.args[0]
        assert command.arguments == [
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
        ]
        assert command.overlay == {
            f"RIFT_CORPUS_{name.upper()}": str(checkout(pin))
            for name, pin in corpus_cache.index_pins().items()
        }

    def test_archive_is_rejected_before_sync(self) -> None:
        with patch("rift_dev.suites.index_pins") as pins:
            result = CliRunner().invoke(
                cli.app, ["test", "corpus", "index", "", "integration.tar.zst"]
            )
        self.assertIsInstance(result.exception, ValueError)
        self.assertIn("requires a local rift-index test build", str(result.exception))
        pins.assert_not_called()
