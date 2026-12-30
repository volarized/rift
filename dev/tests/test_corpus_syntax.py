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
        "context": {"value": "worktree=.", "worktree": "/work/example-project"},
        "page": page,
        "pages": 2,
    }


class CorpusSyntaxTests(unittest.IsolatedAsyncioTestCase):
    async def test_each_corpus_requires_actual_symbol_sources_before_syntax(
        self,
    ) -> None:
        for language, unit in [("typescript", "probe.ts"), ("python", "probe.py")]:
            logical = f"@file/{unit}" if language == "typescript" else "probe"
            identity = f"rift://symbol/local/~/{language}/{logical}#lamp"
            for entry in [
                {"symbol": identity, "sources": [], "closest": []},
                {
                    "symbol": identity,
                    "sources": [],
                    "library": {"name": "rust", "version": "1.98.0"},
                },
                {"symbol": identity + "_other", "sources": [], "closest": []},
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
                    self.assertEqual(call.await_args.args[1]["symbol"], identity)
                    client.source.assert_not_awaited()

    async def test_decorated_hit_selects_the_returned_declaration(self) -> None:
        identity = "rift://symbol/python/probe#lamp"
        uri = "rift://source?namespace=local&path=probe.py#3-7"
        entry = {"symbol": identity, "sources": [{"source": uri}], "pages": 1}
        exact = {"symbols": [entry]}
        call = AsyncMock(
            side_effect=[
                exact,
                exact,
                answer(1, 0, 3, 7, "lamp"),
                answer(2, 1, 4, 6, "am"),
            ]
        )
        client = SimpleNamespace(call=call, source=AsyncMock(return_value=b"lamp"))
        await Corpus.__new__(Corpus).require_symbol_item(
            client, identity, "probe.py", 0, 7, b"@f\nlamp", Path("probe.py")
        )
        self.assertEqual(
            call.await_args_list[1].args,
            ("symbols", {"symbol": identity, "source": uri}),
        )
        client.source.assert_awaited_once_with(uri)

    async def read_pages(self, pages: list[dict]) -> AsyncMock:
        exact = {
            "symbols": [
                {
                    "symbol": "rift://symbol/python/probe#lamp",
                    "name": "lamp",
                    "sources": [
                        {
                            "source": "rift://source?namespace=local&path=probe.py#0-4",
                            "kind": "function",
                        }
                    ],
                    "page": 1,
                    "pages": 1,
                }
            ],
        }
        call = AsyncMock(side_effect=[exact, exact, *pages])
        client = SimpleNamespace(call=call, source=AsyncMock(return_value=b"lamp"))
        corpus = Corpus.__new__(Corpus)
        await corpus.require_symbol_item(
            client,
            "rift://symbol/python/probe#lamp",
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
        self.assertEqual(call.await_count, 4)
        self.assertEqual(call.await_args_list[0].args[0], "symbols")
        self.assertEqual(call.await_args_list[1].args[0], "symbols")
        self.assertEqual(call.await_args_list[2].args[0], "search")
        self.assertEqual(call.call_args.args[1]["page"], 2)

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
            page["pages"] = CONTRIBUTION_PAGES_MAX + 1
        with self.assertRaisesRegex(AssertionError, "page bound"):
            await self.read_pages(pages)
