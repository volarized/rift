"""Sampled syntax validates every advertised page and keeps its page bound."""

import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

from rift_dev.check_corpus import CONTRIBUTION_PAGES_MAX, Corpus


def answer(page: int, index: int, start: int, end: int, source: str) -> dict:
    def literal(value: object) -> dict:
        return {
            "type": "literal",
            "value": str(value),
            "datatype": "http://www.w3.org/2001/XMLSchema#string",
        }

    return {
        "answer": {
            "result": "bindings",
            "variables": ["index", "unit", "start", "end", "source"],
            "bindings": [
                {
                    "index": literal(index),
                    "unit": {
                        "type": "iri",
                        "value": "rift://source?namespace=local&path=probe.py",
                    },
                    "start": literal(start),
                    "end": literal(end),
                    "source": literal(source),
                }
            ],
        },
        "pagination": {"page": page, "pages": 2},
        "revision": "rift://revision/tree/aaaaaaaaaaaaaaaa.1",
    }


class CorpusSyntaxTests(unittest.IsolatedAsyncioTestCase):
    async def read_pages(self, pages: list[dict]) -> AsyncMock:
        call = AsyncMock(side_effect=pages)
        client = SimpleNamespace(call=call)
        corpus = Corpus.__new__(Corpus)
        await corpus.require_symbol_item(
            client,
            "rift://symbol/local/~/python/probe#lamp",
            "probe.py",
            4,
            b"lamp",
            Path("probe.py"),
        )
        return call

    async def test_root_on_first_page_does_not_finish_descendant_validation(
        self,
    ) -> None:
        call = await self.read_pages(
            [answer(1, 0, 0, 4, "lamp"), answer(2, 1, 1, 3, "am")]
        )
        self.assertEqual(call.await_count, 2)
        self.assertEqual(call.call_args.args[1]["page"], 2)
        self.assertEqual(
            call.call_args.args[1]["revision"],
            "rift://revision/tree/aaaaaaaaaaaaaaaa.1",
        )

    async def test_later_descendant_bytes_are_required(self) -> None:
        with self.assertRaisesRegex(AssertionError, "source disagrees"):
            await self.read_pages(
                [answer(1, 0, 0, 4, "lamp"), answer(2, 1, 1, 3, "xx")]
            )

    async def test_root_without_complete_coverage_or_with_excess_pages_refuses(
        self,
    ) -> None:
        warned = answer(1, 0, 0, 4, "lamp")
        warned["warnings"] = [{"code": "dependency_context_pending"}]
        with self.assertRaisesRegex(AssertionError, "complete coverage"):
            await self.read_pages([warned])
        pages = [
            answer(page, 0, 0, 4, "lamp")
            for page in range(1, CONTRIBUTION_PAGES_MAX + 1)
        ]
        for page in pages:
            page["pagination"]["pages"] = CONTRIBUTION_PAGES_MAX + 1
        with self.assertRaisesRegex(AssertionError, "page bound"):
            await self.read_pages(pages)
