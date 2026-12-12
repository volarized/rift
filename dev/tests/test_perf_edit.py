"""Edit timing includes complete syntax acquisition at the edited source revision."""

from __future__ import annotations

import asyncio
import copy
import tempfile
import unittest
from contextlib import ExitStack, asynccontextmanager
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from rift_dev.perf import edit
from rift_dev.query import project_source_unit

MARKER, BODY, SYMBOL = edit.declaration("fastapi", 0)
PATH = edit.PATHS["fastapi"]
CONTENT = b"# original\n" + BODY
START = CONTENT.index(b"def ")
END = len(CONTENT.rstrip(b"\n"))
UNIT = project_source_unit(PATH)
REVISION = "rift://revision/tree/aaaaaaaaaaaaaaaa.1"


def term(value: object, kind: str = "literal") -> dict:
    return {"type": kind, "value": str(value)}


def syntax(page: int) -> dict:
    rows = [
        {
            "symbol": term(SYMBOL, "iri"),
            "index": term(index),
            "kind": term("function_definition" if index == 0 else "identifier"),
            "language": term("python"),
            "unit": term(UNIT, "iri"),
            "start": term(START),
            "end": term(END),
            "source": term(CONTENT[START:END].decode()),
            **({"parent": term(0)} if index else {}),
        }
        for index in ([0, 1] if page == 1 else [2])
    ]
    return {
        "answer": {"result": "bindings", "bindings": rows},
        "revision": REVISION,
        "pagination": {"page": page, "pages": 2, "max_results": 2, "total": 3},
    }


def source() -> dict:
    return {
        "symbols": [
            {
                "symbol": {"fqdn": SYMBOL},
                "revision": REVISION,
                "pagination": {"page": 1, "pages": 1, "total": 1},
                "declarations": [
                    {
                        "path": PATH,
                        "range": {"start": START, "end": END},
                        "source": {
                            "span": {
                                "unit": UNIT,
                                "range": {"start": START, "end": END},
                            },
                            "text": CONTENT[START:END].decode(),
                        },
                    }
                ],
            }
        ]
    }


class EditSyntaxTests(unittest.IsolatedAsyncioTestCase):
    def measurement(self, stack: ExitStack) -> edit.EditRun:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        measurement = edit.EditRun.__new__(edit.EditRun)
        measurement.options = SimpleNamespace(corpus="fastapi")
        measurement.path = root / "exceptions.py"
        measurement.server = SimpleNamespace(
            log_path=root / "server.log", process=SimpleNamespace(pid=1)
        )
        measurement.server.log_path.touch()
        measurement.report = {"edits": []}
        measurement.save = Mock()
        process = SimpleNamespace(
            cpu_times=lambda: SimpleNamespace(user=0, system=0),
            memory_info=lambda: SimpleNamespace(rss=0),
        )
        published = SimpleNamespace(
            time=datetime.now(UTC),
            is_message=lambda _: True,
            label=lambda _: "filesystem",
        )
        for name, value in {
            "host": Mock(return_value={}),
            "wait_publication": AsyncMock(return_value=(100_000_000, published)),
            "wait_lexical": AsyncMock(return_value=(100_000_000, (SYMBOL, REVISION))),
            "log_since": Mock(return_value=""),
            "lines": Mock(return_value=[published]),
            "parse_stages": Mock(return_value=[]),
            "stage_table": Mock(return_value=[]),
            "render_table": Mock(return_value=""),
            "QUERY_MAX_RESULTS": 2,
        }.items():
            stack.enter_context(patch.object(edit, name, value))
        stack.enter_context(patch.object(edit.psutil, "Process", return_value=process))
        stack.enter_context(patch("builtins.print"))
        return measurement

    async def test_clock_stops_after_every_syntax_page(self) -> None:
        waiting = asyncio.Event()
        release = asyncio.Event()

        async def call(name: str, arguments: dict) -> dict:
            if name == "symbols":
                return source()
            self.assertEqual(name, "search")
            self.assertEqual(arguments["revision"], REVISION)
            self.assertIn(f":of <{SYMBOL}>", arguments["query"])
            self.assertEqual(arguments["max_results"], 2)
            if arguments["page"] == 2:
                waiting.set()
                await release.wait()
            return syntax(arguments["page"])

        with ExitStack() as stack:
            measurement = self.measurement(stack)
            clock = stack.enter_context(
                patch.object(
                    edit.time,
                    "perf_counter_ns",
                    side_effect=[0, 2_000_000_000, 2_000_000_000],
                )
            )
            task = asyncio.create_task(
                measurement.measure_edit(
                    SimpleNamespace(call=AsyncMock(side_effect=call)),
                    b"# original\n",
                    0,
                )
            )
            try:
                async with asyncio.timeout(5):
                    await waiting.wait()
                self.assertFalse(task.done())
                self.assertEqual(clock.call_count, 1)
                self.assertEqual(measurement.report["edits"], [])
            finally:
                release.set()
                await task
            sample = measurement.report["edits"][0]
            self.assertEqual(sample["read_seconds"], 2)
            self.assertFalse(sample["d18_pass"])
            self.assertEqual(sample["syntax_pages"], 2)
            self.assertEqual(sample["syntax_elements"], 3)

    async def test_missing_wrong_or_incomplete_syntax_cannot_finish_sample(
        self,
    ) -> None:
        bad_pages = []
        for name in (
            "revision",
            "document",
            "scope",
            "symbol",
            "bytes",
            "parent",
            "index",
            "warning",
            "rows",
            "pages",
            "total",
            "missing",
        ):
            page = syntax(2)
            row = page["answer"]["bindings"][0]
            if name == "revision":
                page["revision"] = "rift://revision/tree/bbbbbbbbbbbbbbbb.1"
            elif name == "document":
                row["unit"] = term(project_source_unit("other.py"), "iri")
            elif name == "scope":
                row["start"] = term(0)
                row["source"] = term(CONTENT[:END].decode())
            elif name == "symbol":
                row["symbol"] = term(SYMBOL + "_other", "iri")
            elif name == "bytes":
                row["source"] = term("wrong bytes")
            elif name == "parent":
                del row["parent"]
            elif name == "index":
                row["index"] = term(1)
            elif name == "warning":
                page["warnings"] = [{"code": "dependency_context_pending"}]
            elif name == "rows":
                page["answer"]["bindings"] = []
            elif name == "missing":
                page["answer"] = {"result": "boolean", "value": False}
            else:
                page["pagination"][name] += 1
            bad_pages.append((name, page))
        for name, last in bad_pages:
            with self.subTest(name=name), ExitStack() as stack:
                measurement = self.measurement(stack)
                client = SimpleNamespace(
                    call=AsyncMock(side_effect=[source(), syntax(1), last])
                )
                clock = stack.enter_context(
                    patch.object(edit.time, "perf_counter_ns", return_value=0)
                )
                with self.assertRaises(ExceptionGroup) as failure:
                    await measurement.measure_edit(client, b"# original\n", 0)
                self.assertIsInstance(failure.exception.exceptions[0], AssertionError)
                self.assertEqual(measurement.report["edits"], [])
                self.assertIn("pending_edit", measurement.report)
                self.assertEqual(clock.call_count, 1)

    async def test_root_and_page_bound_remain_required(self) -> None:
        for name in ("root", "bound"):
            with self.subTest(name=name):
                first = syntax(1)
                if name == "root":
                    first["answer"]["bindings"][0]["index"] = term(3)
                else:
                    first["pagination"].update(
                        pages=edit.CONTRIBUTION_PAGES_MAX + 1,
                        total=2 * (edit.CONTRIBUTION_PAGES_MAX + 1),
                    )
                client = SimpleNamespace(
                    call=AsyncMock(side_effect=[source(), first, syntax(2)])
                )
                with (
                    patch.object(edit, "QUERY_MAX_RESULTS", 2),
                    self.assertRaises(AssertionError),
                ):
                    await edit.read_edit(
                        client, SYMBOL, MARKER, 0, path=PATH, content=CONTENT
                    )

    async def test_source_document_and_bytes_agree_before_syntax_read(self) -> None:
        for name in ("document", "bytes", "scope", "revision", "warning", "pages"):
            with self.subTest(name=name):
                answer = copy.deepcopy(source())
                entry = answer["symbols"][0]
                declaration = entry["declarations"][0]
                if name == "document":
                    declaration["path"] = "other.py"
                elif name == "bytes":
                    declaration["source"]["text"] += "wrong"
                elif name == "scope":
                    declaration["range"]["start"] = 0
                elif name == "revision":
                    entry["revision"] = None
                elif name == "warning":
                    entry["warnings"] = [{"code": "stale_index"}]
                else:
                    entry["pagination"]["pages"] = 2
                client = SimpleNamespace(call=AsyncMock(return_value=answer))
                with self.assertRaises(AssertionError):
                    await edit.read_edit(
                        client, SYMBOL, MARKER, 0, path=PATH, content=CONTENT
                    )
                self.assertEqual(client.call.await_count, 1)


class EditStartupTests(unittest.IsolatedAsyncioTestCase):
    async def test_git_and_non_git_workspaces_initialize_before_readiness(self) -> None:
        for git in [True, False]:
            with self.subTest(git=git):
                await self.check_startup(git)

    async def check_startup(self, git: bool) -> None:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
            path = root / "source.py"
            path.write_bytes(b"# original\n")
            connected = False
            published = False
            lexical = False
            client = object()
            events = []

            def start(*, wait_for_publication: bool) -> None:
                nonlocal published
                self.assertFalse(wait_for_publication)
                published = not git

            @asynccontextmanager
            async def connect(seconds: float):
                nonlocal connected, published
                self.assertEqual(seconds, 120)
                connected = True
                published = True
                events.append("initialize")
                yield client
                events.append("disconnect")

            async def publication(server, offset: int, trigger: str) -> None:
                self.assertTrue(published, "Git workspace needs its first request")
                self.assertTrue(connected, "readiness uses the initialized session")
                self.assertEqual((offset, trigger), (0, "startup"))
                events.append("publication")

            def check_running() -> None:
                nonlocal lexical
                lexical = True
                events.append("lexical")

            async def measure(actual_client, original: bytes, step: int) -> None:
                self.assertIs(actual_client, client)
                self.assertTrue(lexical, "edits wait for the lexical commit")
                self.assertEqual(original, b"# original\n")
                events.append(step)

            measurement = edit.EditRun.__new__(edit.EditRun)
            measurement.path = path
            measurement.options = SimpleNamespace(
                startup_seconds=900, timeout_seconds=120, steps=3
            )
            measurement.server = SimpleNamespace(
                start=start,
                process=SimpleNamespace(pid=1),
                connect=connect,
                read_log=lambda: "lexical commit settled" if lexical else "",
                check_running=check_running,
                close=Mock(),
            )
            measurement.report = {"edits": []}
            measurement.save = Mock()
            measurement.sample = AsyncMock(return_value=None)
            measurement.measure_edit = AsyncMock(side_effect=measure)
            stack.enter_context(patch.object(edit, "wait_publication", publication))
            stack.enter_context(patch.object(edit, "host", return_value={}))
            await measurement.run()
            self.assertEqual(
                events,
                ["initialize", "publication", "lexical", 0, 1, 2, "disconnect"],
            )
            self.assertEqual(path.read_bytes(), b"# original\n")
            measurement.server.close.assert_called_once()
