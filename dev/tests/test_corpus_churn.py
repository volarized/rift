"""The churn case refuses an answer older than the tree its read began with."""

import asyncio
import tempfile
import unittest
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

from rift_dev.check_corpus import CHURN_PROBE_ID, Corpus, churn_source
from rift_dev.query import project_source_unit

PROBE = "probe.rs"


def search_answer(source: str) -> dict:
    def term(kind: str, value: object) -> dict:
        return {"type": kind, "value": str(value)}

    return {
        "answer": {
            "result": "bindings",
            "variables": ["symbol", "unit", "source", "start", "end"],
            "bindings": [
                {
                    "symbol": term("iri", CHURN_PROBE_ID),
                    "unit": term("iri", project_source_unit(PROBE)),
                    "source": term("literal", source),
                    "start": term("literal", 0),
                    "end": term("literal", len(source.encode())),
                }
            ],
        }
    }


def symbols_answer(source: str) -> dict:
    address = f"{project_source_unit(PROBE)}#0-{len(source.encode())}"
    return {"symbols": [{"symbol": CHURN_PROBE_ID, "sources": [{"source": address}]}]}


class CorpusChurnTests(unittest.IsolatedAsyncioTestCase):
    async def churn(self, searched: Callable[[str], str]) -> None:
        """Run the case with a writer that never waits and a `search` that answers with
        what `searched` makes of the source on disk when the read begins."""
        turn = asyncio.sleep
        with tempfile.TemporaryDirectory() as folder:
            probe = Path(folder) / PROBE
            probe.write_text(churn_source(0), encoding="utf-8")

            def on_disk() -> str:
                return probe.read_text(encoding="utf-8").rstrip("\n")

            async def call(tool: str, _request: object) -> dict:
                source = on_disk()
                await turn(0)
                if tool == "symbols":
                    return symbols_answer(source)
                return search_answer(searched(source))

            async def source(_uri: str) -> bytes:
                return on_disk().encode()

            corpus = Corpus.__new__(Corpus)
            corpus.root = Path(folder)
            with (
                patch.object(corpus, "record", create=True),
                patch.object(corpus, "work_seconds", return_value=690.0),
                patch("rift_dev.check_corpus.asyncio.sleep", lambda _seconds: turn(0)),
                patch(
                    "rift_dev.check_corpus.await_filesystem_publication", AsyncMock()
                ),
            ):
                await corpus.churn(
                    SimpleNamespace(call=call, source=source), SimpleNamespace(), PROBE
                )

    async def test_an_answer_of_the_tree_the_read_began_with_passes(self) -> None:
        await self.churn(lambda source: source)

    async def test_an_answer_older_than_the_tree_the_read_began_with_fails(
        self,
    ) -> None:
        first = churn_source(0).rstrip("\n")
        with self.assertRaisesRegex(AssertionError, "was on disk before the read"):
            await self.churn(lambda _source: first)
