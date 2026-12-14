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
    async def test_each_corpus_requires_actual_symbol_sources_before_syntax(
        self,
    ) -> None:
        for language, unit in [("typescript", "probe.ts"), ("python", "probe.py")]:
            address = f"rift://symbol/{language}/probe#lamp"
            logical = f"@file/{unit}" if language == "typescript" else "probe"
            identity = f"rift://symbol/local/~/{language}/{logical}#lamp"
            for entry in [
                {"fqdn": address, "candidates": []},
                {
                    "fqdn": address,
                    "outcome": "unavailable",
                    "reason": "no_results_found",
                },
                {"fqdn": address + "_other", "candidates": []},
            ]:
                with self.subTest(language=language, entry=entry):
                    call = AsyncMock(return_value={"symbols": [entry]})
                    client = SimpleNamespace(call=call, source=AsyncMock())
                    with self.assertRaises(AssertionError):
                        await Corpus.__new__(Corpus).require_symbol_item(
                            client, identity, unit, 0, 4, b"lamp", Path(unit)
                        )
                    self.assertEqual(call.await_count, 1)
                    self.assertEqual(call.await_args.args[0], "symbols")
                    self.assertEqual(call.await_args.args[1]["fqdn"], address)
                    client.source.assert_not_awaited()

    async def read_pages(self, pages: list[dict]) -> AsyncMock:
        exact = {
            "revision": "rift://revision/tree/aaaaaaaaaaaaaaaa.1",
            "symbols": [
                {
                    "fqdn": "rift://symbol/python/probe#lamp",
                    "candidates": [
                        {
                            "symbol": {"fqdn": "rift://symbol/python/probe#lamp"},
                            "sources": [
                                {
                                    "uri": "rift://source?namespace=local&project=local&worktree=local&path=probe.py#0-4"
                                }
                            ],
                        }
                    ],
                }
            ],
        }
        call = AsyncMock(side_effect=[exact, *pages])
        client = SimpleNamespace(call=call, source=AsyncMock(return_value=b"lamp"))
        corpus = Corpus.__new__(Corpus)
        await corpus.require_symbol_item(
            client,
            "rift://symbol/local/~/python/probe#lamp",
            "probe.py",
            0,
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
        self.assertEqual(call.await_count, 3)
        self.assertEqual(call.await_args_list[0].args[0], "symbols")
        self.assertEqual(call.await_args_list[1].args[0], "search")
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
