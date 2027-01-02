"""A server can stop writing stderr before its index is ready."""

import os
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, MagicMock, patch

from rift_dev.check_corpus import Corpus, await_startup_publication
from rift_dev.corpus_cache import pins
from rift_dev.rift_test_client import Server

PUBLISHED = (
    "2026-01-01 00:00:00.000Z INFO  publish   component=index "
    "operation=index.publish trigger=startup  index snapshot published\n"
)


def stop_corpus(*, coverage: bool) -> Corpus:
    with patch.dict(os.environ, RIFT_CORPUS_COVERAGE_ONLY="1" if coverage else "0"):
        os.environ.pop("RIFT_CORPUS_BINARY", None)
        return Corpus(pins()["bun"], Path("rift"), Path("report.json"), "stop")


class CorpusBuildTests(unittest.TestCase):
    def test_release_and_coverage_share_the_case_deadline_and_checks(self) -> None:
        pin = pins()["bun"]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "instrumented"
            release = root / "release"
            release.touch()
            report = root / "report.json"
            config = root / "rift.toml"
            with patch.dict(os.environ, RIFT_CORPUS_BINARY=str(release)):
                timed = Corpus(pin, archive, report, "stop")
                self.assertEqual(timed.binary, release.resolve())
                timed.configure(root=root)
                settings = tomllib.loads(config.read_text())["server"]
                self.assertEqual(settings, {"timeouts": {"index": "30s"}})
                self.assertEqual(timed.preparation_seconds, 120)
                self.assertEqual(timed.server(root / "workspace").startup_seconds, 180)
            with patch.dict(os.environ, RIFT_CORPUS_COVERAGE_ONLY="1"):
                covered = Corpus(pin, archive, report, "stop")
                self.assertEqual(covered.binary, archive.resolve())
                self.assertEqual(covered.work_seconds(), timed.work_seconds())
                self.assertEqual(covered.preparation_seconds, timed.work_seconds())
                server = covered.server(root / "workspace")
                self.assertEqual(server.startup_seconds, covered.work_seconds())
                covered.configure(root=root)
                settings = tomllib.loads(config.read_text())["server"]
                budget = f"{int(timed.work_seconds())}s"
                self.assertEqual(
                    settings, {"timeouts": {"index": budget, "search": budget}}
                )
                with (
                    patch.dict(os.environ, RIFT_CORPUS_BINARY=str(release)),
                    self.assertRaisesRegex(AssertionError, "must run with deadlines"),
                ):
                    Corpus(pin, archive, report, "stop")


class CorpusPublicationTests(unittest.IsolatedAsyncioTestCase):
    async def startup(
        self, *, coverage: bool, first_request: float, search_rows: float
    ) -> None:
        corpus = stop_corpus(coverage=coverage)
        server = MagicMock(spec=Server)
        server.read_log.return_value = PUBLISHED
        server.output_cut.return_value = False
        client = server.connect.return_value.__aenter__.return_value

        def search(_name: str, _request: object) -> None:
            clock.monotonic.return_value += first_request

        def settle(_seconds: float) -> None:
            clock.monotonic.return_value += search_rows
            server.read_log.return_value += "lexical commit settled\n"

        client.call = AsyncMock(side_effect=search)
        with (
            patch("rift_dev.rift_test_client.time") as clock,
            patch("rift_dev.check_corpus.asyncio.sleep", side_effect=settle) as wait,
        ):
            clock.monotonic.return_value = 0.0
            await await_startup_publication(
                server, client, seconds=corpus.preparation_seconds, searchable=True
            )
        client.call.assert_awaited_once_with("search", {"query": "ASK {}"})
        wait.assert_awaited_once()

    async def test_coverage_keeps_its_time_for_the_first_request(self) -> None:
        await self.startup(coverage=True, first_request=188, search_rows=1)

    async def test_coverage_keeps_its_time_for_the_search_rows(self) -> None:
        await self.startup(coverage=True, first_request=1, search_rows=188)

    async def test_release_shares_120_seconds_across_the_start(self) -> None:
        await self.startup(coverage=False, first_request=80, search_rows=40)
        with self.assertRaises(TimeoutError):
            await self.startup(coverage=False, first_request=80, search_rows=40.01)

    async def test_idle_stop_search_runs_after_the_first_lexical_commit(self) -> None:
        corpus = stop_corpus(coverage=True)
        server = MagicMock(spec=Server)
        server.__enter__.return_value = server
        client = server.connect.return_value.__aenter__.return_value
        server.read_log.return_value = PUBLISHED
        server.output_cut.return_value = False

        def settle(_seconds: float) -> None:
            server.read_log.return_value = PUBLISHED + "lexical commit settled\n"

        def search(name: str, _request: object) -> None:
            self.assertEqual(name, "search")
            self.assertIn("lexical commit settled", server.read_log())

        client.call = AsyncMock(side_effect=search)
        with (
            patch.object(corpus, "server", return_value=server),
            patch.object(corpus, "stop") as stop,
            patch.object(corpus, "stop_during_rebuild"),
            patch.object(corpus, "stop_during_history_fill"),
            patch("rift_dev.check_corpus.logged", return_value=[]),
            patch("rift_dev.check_corpus.asyncio.sleep", side_effect=settle),
        ):
            await corpus.stop_states()
        server.connect.assert_called_once_with(corpus.work_seconds())
        client.call.assert_awaited_once()
        stop.assert_called_once_with(server)

    async def test_server_redirects_publication_to_persisted_logs(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root / "server.log"
            log.write_text(
                "rift: standard error reached its byte bound; "
                "later diagnostics are under `rift server logs`\n"
            )
            server = Server(root / "rift", root / "workspace", log)
            records = (
                PUBLISHED,
                (
                    "2026-01-01 00:00:01.000Z INFO  write   component=search "
                    "operation=search.commit outcome=ok  lexical commit settled\n"
                ),
            )
            with (
                patch.object(server, "check_running"),
                patch.object(server, "read_logs", side_effect=records),
                patch(
                    "rift_dev.check_corpus.asyncio.sleep",
                    side_effect=AssertionError("publication already recorded"),
                ),
            ):
                await await_startup_publication(server, seconds=1, searchable=True)

    async def test_map_logs_cannot_evict_this_servers_dependency_context(self) -> None:
        from unittest.mock import Mock

        from rift_dev.trace import PID_KEY, Collector, LogEntry, LogStore

        collector = Collector(logs=LogStore(logs_max=1))
        corpus = Corpus(pins()["fastapi"], Path("rift"), Path("report.json"))
        corpus.telemetry = collector
        server = corpus.server(Path("workspace"))
        server.process = Mock(pid=2)

        def close(pid: int, count: int) -> None:
            collector.logs.keep(
                LogEntry(
                    1,
                    "INFO",
                    "dependency.context",
                    (
                        ("component", "dependency"),
                        ("operation", "dependency.context"),
                        ("span", "closed"),
                        ("entries", "20"),
                        ("degraded", "false"),
                        ("package_manifests", str(count)),
                    ),
                    ((PID_KEY, str(pid)),),
                )
            )

        page = LogEntry(2, "INFO", "mcp.request", (), ((PID_KEY, "2"),))
        with collector.logs.lock:
            close(1, 5)
            close(2, 300)
            collector.logs.keep(page)
        self.assertEqual(collector.logs.dropped.logs, 2)
        with (
            patch(
                "rift_dev.check_corpus.asyncio.sleep",
                side_effect=AssertionError("dependency context already closed"),
            ),
            patch.object(corpus, "visible_manifests", return_value=300) as visible,
            patch.object(corpus, "record", Mock()) as record,
        ):
            await corpus.dependencies(server)
            self.assertEqual(record.call_args.kwargs["read"], 300)
            visible.return_value = 301
            with self.assertRaisesRegex(AssertionError, "300 of 301"):
                await corpus.dependencies(server)
            visible.return_value = 300
            with collector.logs.lock:
                collector.logs.keep(
                    LogEntry(
                        3,
                        "WARN",
                        "dependency context degraded",
                        (("component", "dependency"),),
                        ((PID_KEY, "2"),),
                    )
                )
                collector.logs.keep(page)
            with self.assertRaisesRegex(AssertionError, "dependency resolver"):
                await corpus.dependencies(server)
            with collector.logs.lock:
                close(2, 300)
            with self.assertRaisesRegex(AssertionError, "context 2 times"):
                await corpus.dependencies(server)


class MapPathsTests(unittest.TestCase):
    def test_module_path_ends_before_the_first_member(self) -> None:
        from rift_dev.corpus_assertions import map_paths

        answer = {
            "revision": "4e1b6c1ab5d6ddbd.1",
            "entry_points": [
                "rift://symbol/rust/app#main",
                "rift://symbol/java#Main/main",
            ],
        }
        ranked = {"rift://symbol/python/src/my%20module#Outer/inner"}
        self.assertEqual(map_paths(answer, ranked), {"app", "src/my module"})
