"""A server can stop writing stderr before its index is ready."""

import os
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

from rift_dev.check_corpus import await_lexical_settled, await_startup_publication
from rift_dev.rift_test_client import Server


class CorpusBuildTests(unittest.TestCase):
    def test_release_and_coverage_share_the_case_deadline_and_checks(self) -> None:
        from rift_dev.check_corpus import Corpus
        from rift_dev.corpus_cache import pins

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
            with patch.dict(os.environ, RIFT_CORPUS_COVERAGE_ONLY="1"):
                covered = Corpus(pin, archive, report, "stop")
                self.assertEqual(covered.binary, archive.resolve())
                self.assertEqual(covered.work_seconds(), timed.work_seconds())
                self.assertEqual(covered.preparation_seconds, timed.work_seconds())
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
    async def test_idle_stop_search_runs_after_the_first_lexical_commit(self) -> None:
        from unittest.mock import AsyncMock, MagicMock

        from rift_dev.check_corpus import Corpus
        from rift_dev.corpus_cache import pins

        corpus = Corpus(pins()["bun"], Path("rift"), Path("report.json"), "stop")
        server = MagicMock(spec=Server)
        server.__enter__.return_value = server
        client = server.connect.return_value.__aenter__.return_value
        published = (
            "2026-01-01 00:00:00.000Z INFO  publish   component=index "
            "operation=index.publish trigger=startup  index snapshot published\n"
        )
        server.read_log.return_value = published
        server.output_cut.return_value = False

        def settle(_seconds: float) -> None:
            server.read_log.return_value = published + "lexical commit settled\n"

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
                (
                    "2026-01-01 00:00:00.000Z INFO  publish   component=index "
                    "operation=index.publish trigger=startup  index snapshot published\n"
                ),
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
                await await_startup_publication(server)
                await await_lexical_settled(server)

    async def test_map_logs_cannot_evict_this_servers_dependency_context(self) -> None:
        from unittest.mock import Mock

        from rift_dev.check_corpus import Corpus
        from rift_dev.corpus_cache import pins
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
            "hubs": [{"symbol": "rift://symbol/python/src/my%20module#Outer/inner"}],
        }
        self.assertEqual(map_paths(answer), {"app", "src/my module"})
