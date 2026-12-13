"""Edit timing includes complete syntax acquisition at the edited source revision."""

from __future__ import annotations

import asyncio
import copy
import json
import sqlite3
import tempfile
import unittest
from contextlib import ExitStack, asynccontextmanager, closing
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from rift_dev.corpus_assertions import index_database
from rift_dev.corpus_cache import git as corpus_git
from rift_dev.perf import edit
from rift_dev.query import project_source_unit
from rift_dev.rift_test_client import git_directories

MARKER, BODY, SYMBOL = edit.declaration("fastapi", 0)
PATH = edit.PATHS["fastapi"]
CONTENT = b"# original\n" + BODY
START = CONTENT.index(b"def ")
END = len(CONTENT.rstrip(b"\n"))
UNIT = project_source_unit(PATH)
REVISION = "rift://revision/tree/aaaaaaaaaaaaaaaa.1"
BEFORE = "rift://revision/tree/aaaaaaaaaaaaaaaa.0"
LEXICAL_SYMBOL = f"rift://declaration/python/{PATH}/{MARKER}"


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
    address = edit.symbol_address(SYMBOL)
    return {
        "revision": REVISION,
        "symbols": [
            {
                "fqdn": address,
                "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 1},
                "candidates": [
                    {
                        "symbol": {"fqdn": address, "name": MARKER, "kind": "function"},
                        "sources": [
                            {
                                "uri": f"rift://source?namespace=local&project=local&worktree=local&path={PATH}#{START}-{END}",
                                "language": "python",
                                "origin": {
                                    "location": "project",
                                    "source_kind": "authored",
                                },
                            }
                        ],
                    }
                ],
            }
        ],
    }


def missing() -> dict:
    answer = source()
    answer["revision"] = BEFORE
    answer["symbols"][0]["candidates"] = []
    answer["symbols"][0]["pagination"].update(pages=0, total=0)
    return answer


class EditLexicalTests(unittest.TestCase):
    def test_unversioned_fts_row_and_revision(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            database = index_database(root)
            database.parent.mkdir()
            with closing(sqlite3.connect(database)) as connection:
                connection.executescript("""
                    CREATE TABLE lexical_documents(id INTEGER PRIMARY KEY, identity TEXT,
                        path TEXT, name TEXT);
                    CREATE VIRTUAL TABLE lexical_documents_fts USING fts5(name);
                    CREATE TABLE lexical_index_state(tree_revision TEXT);
                """)
                connection.execute(
                    "INSERT INTO lexical_documents VALUES(1,?,?,?)",
                    (SYMBOL, PATH, MARKER),
                )
                connection.execute(
                    "INSERT INTO lexical_documents_fts(rowid,name) VALUES(1,?)",
                    (MARKER,),
                )
                connection.execute(
                    "INSERT INTO lexical_index_state VALUES(?)", (REVISION,)
                )
                connection.commit()
            self.assertEqual(edit.lexical_state(root, MARKER, PATH), (SYMBOL, REVISION))
            self.assertIsNone(edit.lexical_state(root, MARKER, "other.py"))
            self.assertIsNone(edit.lexical_state(root, "missing", PATH))
            with closing(sqlite3.connect(database)) as connection:
                connection.execute(
                    "UPDATE lexical_index_state SET tree_revision=?",
                    (REVISION.removeprefix("rift://revision/tree/"),),
                )
                connection.commit()
            self.assertEqual(edit.lexical_revision(root), REVISION)

    def test_git_fts_uses_checkout_generation_and_live_projection(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "main"
            root.mkdir()
            corpus_git(root, "init", "-q").output()
            corpus_git(
                root,
                "-c",
                "user.name=ci",
                "-c",
                "user.email=ci@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ).output()
            linked = root.parent / "linked"
            corpus_git(root, "worktree", "add", "-q", "--detach", str(linked)).output()
            registrations = [b"m" * 16, b"l" * 16]
            for checkout, registration in zip(
                (root, linked), registrations, strict=True
            ):
                directories = git_directories(checkout)
                self.assertIsNotNone(directories)
                (directories[0] / "rift-worktree-id").write_bytes(registration)
            database = index_database(root)
            self.assertEqual(database, index_database(linked))
            database.parent.mkdir()
            with closing(sqlite3.connect(database)) as connection:
                connection.executescript("""
                    CREATE TABLE repo_generations(id INTEGER PRIMARY KEY, parent INTEGER, revision TEXT);
                    CREATE TABLE repo_views(scope BLOB, registration BLOB, generation INTEGER);
                    CREATE TABLE repo_paths(generation INTEGER, path TEXT, lexical INTEGER);
                    CREATE TABLE repo_lexical_ready(generation INTEGER PRIMARY KEY);
                    CREATE TABLE repo_lexical_documents(id INTEGER PRIMARY KEY, projection INTEGER, identity TEXT);
                    CREATE VIRTUAL TABLE repo_lexical_fts USING fts5(name, content='');
                    INSERT INTO repo_generations VALUES(1,NULL,'parent'),(2,1,'main'),(3,NULL,'linked');
                    INSERT INTO repo_lexical_ready VALUES(1),(2),(3);
                """)
                connection.executemany(
                    "INSERT INTO repo_views VALUES(?,?,?)",
                    [(b"owner", registrations[0], 2), (b"owner", registrations[1], 3)],
                )
                connection.executemany(
                    "INSERT INTO repo_paths VALUES(?,?,?)", [(1, PATH, 1), (3, PATH, 3)]
                )
                connection.executemany(
                    "INSERT INTO repo_lexical_documents VALUES(?,?,?)",
                    [(1, 1, LEXICAL_SYMBOL), (3, 3, LEXICAL_SYMBOL)],
                )
                connection.executemany(
                    "INSERT INTO repo_lexical_fts(rowid,name) VALUES(?,?)",
                    [(1, MARKER), (3, MARKER)],
                )
                connection.commit()
                self.assertEqual(
                    edit.lexical_state(root, MARKER, PATH), (LEXICAL_SYMBOL, "main")
                )
                self.assertEqual(
                    edit.lexical_state(linked, MARKER, PATH),
                    (LEXICAL_SYMBOL, "linked"),
                )
                for name in (
                    MARKER + "_existing",
                    MARKER.upper(),
                    MARKER.replace("_", "__"),
                    MARKER,
                ):
                    identity = f"rift://declaration/python/{PATH}/{name}"
                    connection.execute(
                        "UPDATE repo_lexical_documents SET identity=? WHERE id=1",
                        (identity,),
                    )
                    connection.execute(
                        "INSERT INTO repo_lexical_fts(repo_lexical_fts) VALUES('delete-all')"
                    )
                    connection.executemany(
                        "INSERT INTO repo_lexical_fts(rowid,name) VALUES(?,?)",
                        [(1, name), (3, MARKER)],
                    )
                    connection.commit()
                    with self.subTest(name=name):
                        expected = (LEXICAL_SYMBOL, "main") if name == MARKER else None
                        self.assertEqual(
                            edit.lexical_state(root, MARKER, PATH), expected
                        )
                self.assertIsNone(edit.lexical_state(root, "missing", PATH))
                self.assertEqual(
                    edit.lexical_revision(root), "rift://revision/tree/main"
                )
                self.assertEqual(
                    edit.lexical_revision(linked), "rift://revision/tree/linked"
                )
                self.assertIsNone(edit.lexical_state(root, MARKER, "other.py"))
                connection.execute("DELETE FROM repo_lexical_ready WHERE generation=2")
                connection.commit()
                self.assertIsNone(edit.lexical_state(root, MARKER, PATH))
                connection.execute("INSERT INTO repo_lexical_ready VALUES(2)")
                connection.execute("INSERT INTO repo_paths VALUES(2,?,NULL)", (PATH,))
                connection.commit()
                self.assertIsNone(edit.lexical_state(root, MARKER, PATH))
                self.assertEqual(
                    edit.lexical_state(linked, MARKER, PATH),
                    (LEXICAL_SYMBOL, "linked"),
                )
                connection.execute(
                    "INSERT INTO repo_views VALUES(?,?,3)",
                    (b"other-owner", registrations[0]),
                )
                connection.commit()
                with self.assertRaisesRegex(
                    AssertionError, "expected one published checkout head"
                ):
                    edit.lexical_state(root, MARKER, PATH)


class EditSyntaxTests(unittest.IsolatedAsyncioTestCase):
    def measurement(self, stack: ExitStack) -> edit.EditRun:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        measurement = edit.EditRun.__new__(edit.EditRun)
        measurement.root = root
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
            "lexical_revision": Mock(return_value=BEFORE),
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
                    SimpleNamespace(
                        source=AsyncMock(return_value=CONTENT[START:END]),
                        call=AsyncMock(side_effect=call),
                    ),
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

    async def test_bun_projection_wait_counts_toward_read_latency(self) -> None:
        waiting = asyncio.Event()
        release = asyncio.Event()

        async def lexical(*_) -> tuple:
            waiting.set()
            await release.wait()
            return 100_000_000, (LEXICAL_SYMBOL, REVISION)

        with ExitStack() as stack:
            measurement = self.measurement(stack)
            measurement.options.corpus = "bun"
            stack.enter_context(patch.object(edit, "wait_lexical", side_effect=lexical))
            read = stack.enter_context(
                patch.object(edit, "read_edit", new_callable=AsyncMock)
            )
            read.return_value = {
                "revision": REVISION,
                "syntax_pages": 1,
                "syntax_elements": 6,
            }
            clock = stack.enter_context(
                patch.object(
                    edit.time,
                    "perf_counter_ns",
                    side_effect=[0, 2_000_000_000, 2_000_000_000],
                )
            )
            task = asyncio.create_task(
                measurement.measure_edit(SimpleNamespace(), b"// original\n", 0)
            )
            try:
                async with asyncio.timeout(5):
                    await waiting.wait()
                read.assert_not_awaited()
                self.assertEqual(clock.call_count, 1)
                self.assertEqual(measurement.report["edits"], [])
            finally:
                release.set()
                await task
            sample = measurement.report["edits"][0]
            self.assertEqual(sample["read_seconds"], 2)
            self.assertFalse(sample["d18_pass"])
            marker, body, symbol = edit.declaration("bun", 0)
            self.assertEqual(read.await_args.args[1:], (symbol, marker, 0))
            self.assertEqual(
                read.await_args.kwargs,
                {
                    "path": edit.PATHS["bun"],
                    "content": b"// original\n" + body,
                    "previous_revision": BEFORE,
                },
            )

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
                    source=AsyncMock(return_value=CONTENT[START:END]),
                    call=AsyncMock(side_effect=[source(), syntax(1), last]),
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
                    source=AsyncMock(return_value=CONTENT[START:END]),
                    call=AsyncMock(side_effect=[source(), first, syntax(2)]),
                )
                with (
                    patch.object(edit, "QUERY_MAX_RESULTS", 2),
                    self.assertRaises(AssertionError),
                ):
                    await edit.read_edit(
                        client,
                        SYMBOL,
                        MARKER,
                        0,
                        path=PATH,
                        content=CONTENT,
                        previous_revision=BEFORE,
                    )

    async def test_source_document_and_bytes_agree_before_syntax_read(self) -> None:
        for name in ("document", "bytes", "scope", "revision", "warning", "pages"):
            with self.subTest(name=name):
                answer = copy.deepcopy(source())
                entry = answer["symbols"][0]
                source_value = entry["candidates"][0]["sources"][0]
                if name == "document":
                    source_value["uri"] = source_value["uri"].replace(PATH, "other.py")
                elif name == "bytes":
                    source_value["uri"] = source_value["uri"].replace(
                        f"#{START}-{END}", f"#{START}-{END - 1}"
                    )
                elif name == "scope":
                    source_value["uri"] = source_value["uri"].replace(
                        f"#{START}-", "#0-"
                    )
                elif name == "revision":
                    answer["revision"] = None
                elif name == "warning":
                    entry["warnings"] = [{"code": "stale_index"}]
                else:
                    entry["pagination"]["pages"] = 2
                client = SimpleNamespace(
                    source=AsyncMock(return_value=CONTENT[START:END]),
                    call=AsyncMock(return_value=answer),
                )
                with self.assertRaises(AssertionError):
                    await edit.read_edit(
                        client,
                        SYMBOL,
                        MARKER,
                        0,
                        path=PATH,
                        content=CONTENT,
                        previous_revision=BEFORE,
                    )
                self.assertEqual(client.call.await_count, 1)


class EditPendingTests(unittest.IsolatedAsyncioTestCase):
    async def test_only_pre_write_absence_retries_same_symbol_before_complete_syntax(
        self,
    ) -> None:
        client = SimpleNamespace(
            source=AsyncMock(return_value=CONTENT[START:END]),
            call=AsyncMock(side_effect=[missing(), source(), syntax(1), syntax(2)]),
        )
        with patch.object(edit, "QUERY_MAX_RESULTS", 2):
            result = await edit.read_edit(
                client,
                SYMBOL,
                MARKER,
                0,
                path=PATH,
                content=CONTENT,
                previous_revision=BEFORE,
            )
        self.assertEqual(result["retry_count"], 1)
        self.assertEqual(json.loads(result["attempts"][0]), missing())
        self.assertEqual(result["revision"], REVISION)
        self.assertEqual(result["syntax_pages"], 2)
        self.assertEqual(result["syntax_elements"], 3)
        calls = client.call.await_args_list
        self.assertEqual(calls[0], calls[1])
        self.assertEqual(
            calls[0].args,
            ("symbols", {"fqdn": edit.symbol_address(SYMBOL), "max_results": 10}),
        )
        self.assertEqual(
            [call.args[0] for call in calls], ["symbols", "symbols", "search", "search"]
        )

    async def test_permanent_absence_cannot_finish_before_deadline(self) -> None:
        client = SimpleNamespace(
            source=AsyncMock(return_value=CONTENT[START:END]),
            call=AsyncMock(return_value=missing()),
        )
        with self.assertRaises(TimeoutError):
            async with asyncio.timeout(0.03):
                await edit.read_edit(
                    client,
                    SYMBOL,
                    MARKER,
                    0,
                    path=PATH,
                    content=CONTENT,
                    previous_revision=BEFORE,
                )
        self.assertGreater(client.call.await_count, 1)

    async def test_other_absence_and_unavailability_fail_without_retry(self) -> None:
        for name in (
            "identity",
            "revision",
            "message",
            "alternatives",
            "malformed",
            "coverage",
            "preparing",
            "stale_source",
            "no_previous",
        ):
            answer = missing()
            entry = answer["symbols"][0]
            if name == "identity":
                entry["fqdn"] += "_other"
            elif name == "revision":
                answer["revision"] = REVISION
            elif name == "message":
                entry["message"] = "wrong"
            elif name == "alternatives":
                entry["pagination"]["total"] = 1
            elif name == "malformed":
                del entry["fqdn"]
            elif name == "stale_source":
                answer = source()
                answer["revision"] = BEFORE
            elif name in ("coverage", "preparing"):
                answer["symbols"] = [
                    {
                        "fqdn": edit.symbol_address(SYMBOL),
                        "outcome": "unavailable",
                        "reason": "insufficient_coverage"
                        if name == "coverage"
                        else "index_preparing",
                    }
                ]
            client = SimpleNamespace(
                source=AsyncMock(return_value=CONTENT[START:END]),
                call=AsyncMock(return_value=answer),
            )
            with self.subTest(name=name), self.assertRaises(AssertionError):
                await edit.read_edit(
                    client,
                    SYMBOL,
                    MARKER,
                    0,
                    path=PATH,
                    content=CONTENT,
                    previous_revision=None if name == "no_previous" else BEFORE,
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
