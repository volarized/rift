"""Fetch pinned trees or run their bounded suites through the compiled Rift binary."""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
import tempfile
import time
import traceback
from collections.abc import Callable, Iterator, Sequence
from datetime import UTC, datetime, timedelta
from itertools import batched
from pathlib import Path
from urllib.parse import urlsplit

from rift_dev.corpus_assertions import (
    CONTEXT_DEGRADED,
    CONTEXT_SPAN,
    HELD_UNPARSED_RECORD,
    PROBE_PATH,
    PROBE_SOURCE,
    READ_COUNT,
    SYMBOL_COUNT,
    active_stdout,
    build_records,
    check_map_pages,
    checkout_paths,
    chunked_answer,
    chunked_warnings,
    churn_answer,
    database_bytes,
    declaration_pool,
    language_counts,
    last_line_pattern,
    lexical_content,
    lexical_unit_count,
    logged_read_warnings,
    map_paths,
    no_failed_builds,
    number,
    open_history_batch,
    probe_units,
    records,
    sample_symbols,
    startup_published,
    stop_sizes,
    symbol_pool,
    syntax_elements,
    token_past_chunk,
    unit_path,
    warnings,
)
from rift_dev.corpus_cache import Pin, git
from rift_dev.local_index_read import settled_local as read_settled_local
from rift_dev.log_records import (
    DATABASE_CLOSE,
    STAGE_ENDED,
    Line,
    instant,
    stop_measurements,
)
from rift_dev.machine import machine, machine_line
from rift_dev.nextest_run import CollectionSummary, retained_collector
from rift_dev.query import (
    bindings,
    iri,
    literal,
    optional_iri,
    retrieval_batch_request,
    retrieval_request,
)
from rift_dev.rift_test_client import (
    LOG_FILTER,
    Client,
    FailureLimit,
    Json,
    JsonObject,
    Server,
    ToolFailure,
    array_value,
    candidate_binary,
    collector_counts,
    gate_deadline,
    object_value,
    only_symbol,
    require,
    source_range,
    string_value,
    symbol_address,
    symbol_sources,
    utc_now,
)
from rift_dev.trace import (
    PID_KEY,
    TEST_CASE_KEY,
    Collector,
    LogEntry,
    LogStore,
    resource_attribute,
)

# The OpenTelemetry specification's "Disable the SDK for all signals"; any value other than
# "true" leaves the export enabled.
SDK_DISABLED = "OTEL_SDK_DISABLED"

# The budgets bounding one corpus case each stand strictly inside the one outside them,
# so a breach fails naming the action that ran long instead of tearing down whatever the
# next budget out was waiting on:
#
#     STEADY_READ_SECONDS < READINESS_SECONDS < READ_SECONDS < CONVERGENCE_SECONDS
#                                                            < Corpus.work_seconds()
#
# READINESS_SECONDS is what the corpus writes to `server.timeouts.index`. The server
# answers one read within it, or fails it with `temporarily_unavailable`. A client
# deadline equal to that budget tears the transport down at the instant the server answers,
# so a read whose lane genuinely needs the whole budget can never deliver the answer the
# contract promises. The read carries the budget plus room for that answer to arrive.
READINESS_SECONDS = 30.0
# Pages one sampled symbol read may follow before its declaration must have appeared.
CONTRIBUTION_PAGES_MAX = 50
READ_SECONDS = READINESS_SECONDS + 10.0
# A tool's first read waits for the first index of the workspace, so it gets the whole read
# budget. Every read after it waits at most for the rebuild of the latest writes, which
# reads only the files they changed. The steady budget bounds that wait. It stands inside
# the readiness budget, so a rebuild that takes longer fails the case here instead of
# hiding in the room of the first read.
STEADY_READ_SECONDS = READINESS_SECONDS * 2 / 3
# One `settled_local` call resends a read until the index is ready, so it spans the
# startup snapshot's publication, the wait for the next poll, the
# server's answer, and the client's own handling of that answer. Over 17 passing runs of
# the `nextjs` workspace case the interval from the first `search` to the return from
# `settled_local` was 44.79 to 59.12 seconds: publication of the startup snapshot 41.68 to
# 52.72 seconds after the first call, up to 3.36 seconds until the next poll, a server
# answer of 1.35 to 1.63 seconds, and 1.16 to 2.34 seconds of client handling. A bound of
# 60 seconds left 0.88 seconds at the closest, and job 111716521102 crossed it by at most
# 0.53 seconds with the server's answer already sent at 58.47 seconds. The bound is twice
# the longest passing interval, 59.12 seconds, rounded up. Callers are the `workspace`
# case of `bun`, `nextjs`, and `fastapi` (the `shallow` read only for `fastapi`) and the
# `nextjs` `churn` case, with work budgets of 570, 930, 690, and 210 seconds for
# Bun workspace, Next.js workspace, Next.js churn, and FastAPI, respectively.
# The bound stands inside the smallest, `fastapi` at 210. A case where every read
# ran to this bound would reach its work budget first and fail there, naming the action.
LOCAL_PREPARATION_SECONDS = 120.0
# Seconds a case keeps inside its own deadline for the served tree's removal,
# the report write, and the process exit. Nextest allows the same grace after
# it ends a corpus case, so the two bounds agree on what cleanup costs.
CLEANUP_RESERVE_SECONDS = 30.0
# The Bun and Next.js workspace cases measure the full declaration sample and two
# further cold starts. Bun took 463 seconds before its final cold start and checks,
# which took 64 seconds. Next.js reached 621 seconds before persistence, then used
# most of the remaining 129 seconds before removal and the final cold-start checks.
# Keep each allowance in sync with its Nextest override and CI step limit.
WORKSPACE_ALLOWANCE_SECONDS = {"bun": 60, "nextjs": 240}
SEED = 34
POLL_SECONDS = 0.1
OBSERVATION_SECONDS = 60.0
# `SYNTAX_FILE_BYTES_DEFAULT`; the corpus preserves the syntax provider's defaults.
SYNTAX_FILE_BYTES = 4 << 20
STARTUP_PUBLICATION = "the startup index publication"
SAMPLE_LANGUAGES = {
    "bun": ("rust", "typescript", "typescript:tsx"),
    "nextjs": ("rust", "typescript", "typescript:tsx"),
    "fastapi": ("python",),
}
REQUIRED_LANGUAGES = {
    "bun": {"rust", "typescript"},
    "nextjs": {"typescript"},
    "fastapi": {"python"},
}
# These paths yielded the declaration samples at the pinned revisions.
# Fixture discovery keeps the sampling contract when a pin changes.
BUN_SAMPLE_PATHS = (
    "packages/bun-types/test.d.ts",
    "src/runtime/cli/test/parallel/Coordinator.rs",
    "src/runtime/cli/test/Scanner.rs",
    "src/runtime/cli/test/ChangedFilesFilter.rs",
    "src/patch_jsc/testing.rs",
    "src/bundler/defines.rs",
    "src/runtime/cli/test/parallel/Worker.rs",
    "packages/bun-types/test-globals.d.ts",
    "src/runtime/cli/init/react-tailwind/src/APITester.tsx",
    "src/runtime/cli/init/react-app/src/APITester.tsx",
    "src/runtime/cli/test/parallel/Frame.rs",
    "src/runtime/cli/init/react-shadcn/src/APITester.tsx",
    "src/runtime/cli/test/Timings.rs",
    "bench/stress/hot-reload-files/stress-test.ts",
    "src/jsc/bindgen_test.rs",
    "src/dispatch/tests/shape.rs",
    "src/runtime/cli/test/parallel/Channel.rs",
    "src/runtime/cli/test/parallel/aggregate.rs",
    "bench/test/isolate/setup.ts",
)
NEXTJS_SAMPLE_PATHS = (
    "turbopack/crates/turbo-persistence/src/tests.rs",
    "turbopack/crates/turbo-tasks-backend/tests/effects.rs",
    "crates/next-code-frame/src/tests.rs",
    "crates/next-custom-transforms/tests/fixture.rs",
    "turbopack/crates/turbo-tasks-backend/tests/errors.rs",
    "turbopack/crates/turbo-tasks-backend/tests/debug.rs",
    "turbopack/crates/turbo-tasks-backend/tests/derive_value_to_string.rs",
    "crates/next-custom-transforms/tests/errors.rs",
    "turbopack/crates/turbo-tasks-backend/tests/collectibles.rs",
    "turbopack/crates/turbo-tasks-backend/tests/call_types.rs",
    "crates/next-custom-transforms/tests/full.rs",
    "turbopack/crates/turbo-tasks-backend/tests/bug.rs",
    "turbopack/crates/turbo-tasks-backend/tests/basic.rs",
    "turbopack/crates/turbo-tasks-backend/tests/all_in_one.rs",
    "turbopack/crates/turbo-tasks-backend/tests/bug2.rs",
    "turbopack/crates/turbo-tasks-backend/tests/detached.rs",
    "turbopack/crates/turbo-tasks-backend/tests/emptied_cells.rs",
    "turbopack/crates/turbo-tasks-backend/tests/emptied_cells_session_dependent.rs",
    "crates/next-custom-transforms/tests/telemetry.rs",
    "crates/next-build-test/src/main.rs",
    "examples/with-sentry/pages/api/test1.ts",
    "examples/with-sentry/pages/api/test2.ts",
    "examples/with-sentry/pages/api/test3.ts",
    "examples/with-sentry/pages/api/test4.ts",
    "examples/with-sentry/pages/client/test1.tsx",
    "examples/with-sentry/pages/client/test2.tsx",
    "examples/with-sentry/pages/client/test3.tsx",
    "examples/with-sentry/pages/client/test4.tsx",
    "examples/with-sentry/pages/client/test5.tsx",
    "examples/with-sentry/pages/ssr/test1.tsx",
    "examples/with-sentry/pages/ssr/test2.tsx",
    "examples/with-sentry/pages/ssr/test3.tsx",
    "examples/with-sentry/pages/ssr/test4.tsx",
)
CORPUS_COLUMNS = ("symbol", "name", "kind", "language", "path", "unit", "start", "end")
PATH_HIT_LIMIT = 1000
# A sampled declaration without a canonical identity is checked against its hit's source.
SAMPLE_COLUMNS = (*CORPUS_COLUMNS, "source")
SAMPLE_LANGUAGE_BY_SUFFIX = {
    ".rs": "rust",
    ".ts": "typescript",
    ".mts": "typescript",
    ".cts": "typescript",
    ".tsx": "typescript:tsx",
    ".py": "python",
    ".pyi": "python",
}


def sample_paths(visible: Sequence[str]) -> dict[str, list[str]]:
    """Group fixture candidates that are literal under the served glob selector.

    The exact-path search still checks each candidate against the served index.

    >>> sample_paths(["src/test.rs", "app/[slug]/page.tsx"])
    {'rust': ['src/test.rs']}
    >>> sample_paths(["README.md"])
    {}
    """
    paths: dict[str, list[str]] = {}
    for path in visible:
        language = SAMPLE_LANGUAGE_BY_SUFFIX.get(Path(path).suffix)
        if (
            language is not None
            and path.isascii()
            and all(character.isalnum() or character in "/_.-" for character in path)
        ):
            paths.setdefault(language, []).append(path)
    return paths


def corpus_request(parameters: JsonObject) -> JsonObject:
    """Project corpus facts through the served SPARQL retrieval service."""
    columns = list(CORPUS_COLUMNS)
    if parameters.get("target") == "file":
        columns.extend(("target", "size"))
    include = array_value(parameters.get("include", []), "retrieval include")
    for field in ("source", "score"):
        if field in include:
            columns.append(field)
    return retrieval_request(parameters, columns)


def sample_path_request(path: str, query: str = "test") -> JsonObject:
    return {
        "query": query,
        "target": "symbol",
        "paths": {"include": [path]},
        "max_results": PATH_HIT_LIMIT,
        "order": "identity",
    }


async def read_sample_paths(
    client: Client, paths: Sequence[str], *, seconds: float
) -> list[list[JsonObject]]:
    """Read each exact path under the original preparation deadline.

    >>> from unittest.mock import AsyncMock, patch
    >>> from typing import cast
    >>> async def split_sample():
    ...     failure = ToolFailure("search", "", "limit_exceeded", "", "never", identity="rift.search.query_deadline_exceeded")
    ...     with patch(__name__ + "._read_sample_query", new_callable=AsyncMock) as query:
    ...         query.side_effect = [failure, [[{"path": "a.ts"}]], [[{"path": "b.ts"}]]]
    ...         grouped = await read_sample_paths(cast(Client, object()), ["a.ts", "b.ts"], seconds=1)
    ...         return grouped, [call.args[1] for call in query.await_args_list]
    >>> asyncio.run(split_sample())
    ([[{'path': 'a.ts'}], [{'path': 'b.ts'}]], [['a.ts', 'b.ts'], ['a.ts'], ['b.ts']])
    """

    async def read(paths: Sequence[str]) -> list[list[JsonObject]]:
        try:
            return await _read_sample_query(client, paths, seconds=seconds)
        except ToolFailure as failure:
            if (
                len(paths) == 1
                or failure.identity != "rift.search.query_deadline_exceeded"
            ):
                raise
        middle = len(paths) // 2
        return await read(paths[:middle]) + await read(paths[middle:])

    async with gate_deadline("sample paths", seconds):
        return await read(paths)


async def _read_sample_query(
    client: Client, paths: Sequence[str], *, seconds: float
) -> list[list[JsonObject]]:
    """Read independently ranked exact paths through one retained graph query."""
    requests = [sample_path_request(path) for path in paths]
    multiple = len(paths) > 1
    request = (
        retrieval_batch_request(requests, SAMPLE_COLUMNS)
        if multiple
        else retrieval_request(requests[0], SAMPLE_COLUMNS)
    )
    answer = await settled_local(client, "search", request, seconds=seconds)
    warnings(answer)
    rows = bindings(answer)
    count = number(answer.get("pages"), "sample page count")
    require(
        0 <= count <= len(paths) * PATH_HIT_LIMIT, "sample page count exceeds hit bound"
    )
    grouped: list[list[JsonObject]] = [[] for _ in paths]
    context = answer.get("context")
    previous = -1
    for page in range(max(count, 1)):
        if page:
            request["page"] = page + 1
            answer = await client.call("search", request)
            warnings(answer)
            rows = bindings(answer)
            require(answer.get("context") == context, "sample context changed")
        require(
            answer.get("page") == page + 1 and answer.get("pages") == count,
            "sample pagination changed",
        )
        require(count > 0 or not rows, "sample returned rows without pages")
        for row in rows:
            slot = int(literal(row, "slot")) if multiple else 0
            require(
                0 <= slot < len(paths) and slot >= previous, "sample slot out of order"
            )
            require(
                literal(row, "path") == paths[slot],
                "literal sample path matched another file",
            )
            require(
                len(grouped[slot]) < PATH_HIT_LIMIT, "sample slot exceeds hit bound"
            )
            grouped[slot].append(
                {key: value for key, value in row.items() if key != "slot"}
            )
            previous = slot
    return grouped


def churn_source(edit: int) -> str:
    # Every text has one length: `symbols` returns a byte range and a later read fetches its
    # bytes, so a write between the two leaves the range right.
    return f"pub fn corpus_probe() {{ let value = {edit:04}; }}\n"


CHURN_PROBE_ID = "rift://symbol/rust/rift_corpus_probe#corpus_probe"
CHURN_REQUESTS: dict[str, JsonObject] = {
    "search": {
        "query": f"SELECT (<{CHURN_PROBE_ID}> AS ?symbol) ?unit ?source ?start ?end "
        f"{{ ?element :of <{CHURN_PROBE_ID}>; :index 0; :source ?source; "
        ":range [ :unit ?unit; :start ?start; :end ?end ] }"
    },
    "symbols": {"symbol": symbol_address(CHURN_PROBE_ID)},
}
CHURN_TOOLS: dict[str, str] = {}
# The convergence loop resends every churn tool until the newest source lands, so it
# stands outside the reads it repeats: one whole read budget for each of them.
CONVERGENCE_SECONDS = READ_SECONDS * len(CHURN_REQUESTS)


class Corpus:
    """One disposable corpus checkout, its external evidence, and tested actions."""

    def __init__(
        self, pin: Pin, binary: Path, report: Path, case: str = "workspace"
    ) -> None:
        require(case in ("workspace", "stop", "churn"), f"unknown corpus case: {case}")
        require(case != "stop" or pin.name == "bun", "only bun has a stop case")
        require(case != "churn" or pin.name == "nextjs", "only nextjs has a churn case")
        self.pin = pin
        self.case = case
        supplied = os.environ.get("RIFT_CORPUS_BINARY")
        self.coverage_only = os.environ.get("RIFT_CORPUS_COVERAGE_ONLY") == "1"
        require(
            supplied is None or not self.coverage_only,
            "a supplied corpus binary must run with deadlines",
        )
        self.binary = (
            candidate_binary(Path(supplied))
            if supplied is not None
            else binary.resolve()
        )
        self.preparation_seconds = (
            self.work_seconds() if self.coverage_only else LOCAL_PREPARATION_SECONDS
        )
        self.report = report.resolve()
        self.actions: list[Json] = []
        self.servers: list[Server] = []
        self.evidence: list[Json] = []
        self.stops: list[JsonObject] = []
        self.root = Path()
        self.sequence = 0
        self.started = time.monotonic()
        self.mark = utc_now()
        # The action `mark` is the end of; None before the first one finishes.
        self.last_action: str | None = None
        # The OTLP collector every server of the case exports to; None outside `run`.
        self.telemetry: Collector | None = None
        self.dependency_logs = LogStore()

    def observe_dependency(self, entry: LogEntry) -> None:
        # Map pages can evict the startup records from the collector before
        # the last page arrives. Keep the resolver's evidence separately.
        if entry.body in (CONTEXT_SPAN, CONTEXT_DEGRADED):
            with self.dependency_logs.lock:
                self.dependency_logs.keep(entry)

    def record(self, action: str, **values: Json) -> None:
        """Append one finished action.

        `started_at` is when the previous action finished, or the case began, and
        `ended_at` is now, both UTC: the interval holds everything the action did.
        """
        ended = utc_now()
        entry: JsonObject = {
            "action": action,
            **values,
            "started_at": self.mark,
            "ended_at": ended,
            "elapsed_seconds": time.monotonic() - self.started,
        }
        self.mark = ended
        self.last_action = action
        self.actions.append(entry)

    def server(self, root: Path | None = None) -> Server:
        if self.case == "workspace" and self.telemetry is not None and not self.servers:
            with self.telemetry.logs.lock:
                self.telemetry.logs.observe = self.observe_dependency
        self.sequence += 1
        server = Server(
            self.binary,
            root or self.root,
            self.report.parent / f"{self.report.stem}.server-{self.sequence}.log",
            startup_seconds=self.preparation_seconds if self.coverage_only else 180.0,
            env={
                # Keep the synchronous rebuild and history starts visible on bounded
                # stderr. The log store and telemetry keep the full capture above.
                "RUST_LOG": "warn,rift_mcp::validation=debug,rift_mcp::history=debug",
                "NO_COLOR": "1",
                "OTEL_RESOURCE_ATTRIBUTES": resource_attribute(
                    TEST_CASE_KEY, self.test_case_name()
                ),
                # The server uses the same enabled SDK policy as its parent.
                SDK_DISABLED: "false",
            },
            collector=self.telemetry,
        )
        self.servers.append(server)
        return server

    def test_case_name(self) -> str:
        """The `test.case.name` every server of this case carries: the nextest attempt
        that runs the case, as the nextest runner files telemetry under it, else the
        repository and case."""
        return (
            os.environ.get("NEXTEST_ATTEMPT_ID")
            or f"corpus:{self.pin.name}:{self.case}"
        )

    def work_seconds(self) -> float:
        """The wall clock this case's own actions get.

        Nextest ends the case at its configured deadline, so the actions stop before
        it: the reserve is the room the served tree's removal, the report write,
        and the process exit need inside that same deadline. A case that crosses
        this bound fails naming the action it was running, instead of being
        killed with no evidence of where it stood.
        """
        deadline = self.pin.seconds
        if self.case == "workspace":
            deadline += WORKSPACE_ALLOWANCE_SECONDS.get(self.pin.name, 0)
        return max(deadline - CLEANUP_RESERVE_SECONDS, 1.0)

    async def run(self) -> None:
        """A timeout fails the suite after server cleanup writes its evidence.

        The OTLP collector starts before the first server and stops after the served
        tree, and with it the last server, is gone.
        """
        started = time.monotonic()
        self.started = started
        self.mark = utc_now()
        status = "failed"
        failure = ""
        budget = self.work_seconds()
        self.report.parent.mkdir(parents=True, exist_ok=True)
        facts = machine()
        print(machine_line(facts), flush=True)
        work_timeout = asyncio.timeout(budget)
        try:
            async with work_timeout:
                with (
                    retained_collector(
                        self.report.parent / f"{self.report.stem}.telemetry"
                    ) as telemetry,
                    tempfile.TemporaryDirectory(
                        prefix=f"rift-corpus-{self.pin.name}-"
                    ) as directory,
                ):
                    self.telemetry = telemetry
                    await self.tree(Path(directory).resolve())
                elapsed = time.monotonic() - started
                require(
                    elapsed <= budget,
                    f"{self.pin.name}: elapsed {elapsed:.3f}s exceeded {budget}s",
                )
                status = "passed"
        except BaseException as error:
            failure = "".join(traceback.format_exception(error))
            # Issue #578: the FastAPI action deadline expired entering shallow history.
            # Preserve the traceback and artifacts; other errors remain failures.
            if (
                self.pin.name == "fastapi"
                and self.case == "workspace"
                and self.last_action == "symlink_root"
                and type(error) is TimeoutError
                and work_timeout.expired()
            ):
                status = "xfail"
                print(
                    "XFAIL https://github.com/volarized/rift/issues/578: "
                    "FastAPI action deadline expired after symlink_root",
                    file=sys.stderr,
                    flush=True,
                )
            else:
                raise
        finally:
            try:
                telemetry_artifact = self.write_telemetry_artifact()
            except (OSError, TypeError, ValueError) as error:
                telemetry_artifact = {
                    "path": str(
                        self.report.parent
                        / f"{self.report.stem}.telemetry"
                        / "telemetry.jsonl.gz"
                    ),
                    "error": str(error),
                }
            self.report.write_text(
                json.dumps(
                    {
                        "corpus": self.pin.name,
                        "case": self.case,
                        "coverage_only": self.coverage_only,
                        "binary": str(self.binary),
                        "commit": self.pin.commit,
                        "seed": SEED,
                        "machine": facts,
                        "status": status,
                        "failure": failure,
                        "evidence": self.evidence,
                        "stops": self.stops,
                        "collector": self.collector_counts(),
                        "telemetry_artifact": telemetry_artifact,
                        "elapsed_seconds": time.monotonic() - started,
                        "actions": self.actions,
                    },
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )

    def collector_counts(self) -> JsonObject | None:
        """What the case's collector received and dropped; None before it started."""
        return collector_counts(self.telemetry)

    def write_telemetry_artifact(self) -> JsonObject | None:
        """Read final collection accounting after bounded collector shutdown."""
        if self.telemetry is None:
            return None
        directory = self.report.parent / f"{self.report.stem}.telemetry"
        summary = CollectionSummary.model_validate_json(
            (directory / "telemetry-summary.json").read_bytes()
        )
        return {
            "path": str(directory / "telemetry.jsonl.gz"),
            "summary": str(directory / "telemetry-summary.json"),
            "received": summary.received,
            "retained": summary.retained,
            "omitted": summary.omitted,
            "received_bytes": summary.received_bytes,
            "errors": list(summary.errors),
            "collector_dropped": dict(summary.cache_evictions.counts()),
        }

    async def tree(self, directory: Path) -> None:
        """Run the case; on failure keep each server's evidence before the tree goes."""
        try:
            await self.cases(directory)
        except BaseException:
            self.collect_evidence()
            raise

    def stop(self, server: Server) -> None:
        """Stop `server`, then keep its database sizes and persisted records.

        The served tree still exists here. The report's `stops` entry names the
        records file, or the error of a records read that failed; a failed read
        never fails the case. From the records of this server alone it also carries
        the `database.close` values (`database_close`: `busy`, `log`, and
        `checkpointed` per database) and the `stop stage ended` values (`stop_stages`:
        `stage`, `remaining`, `outcome`). `lacks` names each kind the records did
        not hold, and `records_lines` counts the records read.
        """
        server.stop()
        entry: JsonObject = {
            "stderr": str(server.log_path),
            "sizes": stop_sizes(server.root),
            "records": str(server.records_path),
        }
        try:
            text = server.read_records()
        except (OSError, RuntimeError, ValueError) as error:
            entry["records"] = None
            entry["records_error"] = str(error)
            entry["lacks"] = [DATABASE_CLOSE, STAGE_ENDED]
        else:
            measured = stop_measurements(text, instant(server.started_at))
            entry["records_lines"] = measured["records_lines"]
            entry["database_close"] = list(measured["database_close"])
            entry["stop_stages"] = list(measured["stop_stages"])
            entry["lacks"] = list(measured["lacks"])
        self.stops.append(entry)

    def collect_evidence(self) -> None:
        """Keep every server's stderr, proxy stderr, and persisted records of a failed case.

        The files sit beside the report. The report names them, and the newest part of
        each stream is written to stderr, which a pass never receives. The served
        tree still exists here, so `rift server logs` can read its `.rift/metrics`.
        """
        previous = self.last_action
        lower_bound = (
            f"the end of the last recorded action, {previous}; the failing action "
            "began at or after it"
            if previous is not None
            else "the start of the case; no action had finished"
        )
        for index, server in enumerate(self.servers, 1):
            since = max(self.mark, server.started_at)
            bound = (
                lower_bound
                if since == self.mark
                else "the start of this server, later than the last recorded action"
            )
            for note in server.evidence(since, bound):
                sys.stderr.write(note if note.endswith("\n") else note + "\n")
            self.evidence.append(
                {
                    "server": index,
                    "root": str(server.root),
                    "stderr": str(server.log_path),
                    "stderr_cut": server.output_cut(server.read_log()),
                    "proxy_stderr": [str(path) for path in server.proxy_logs],
                    "records": str(server.records_path),
                    "window": str(server.window_path),
                    "window_since": since,
                    "window_lower_bound": bound,
                }
            )
        sys.stderr.flush()

    async def cases(self, directory: Path) -> None:
        self.root = directory / "workspace"
        self.pin.checkout(self.root)
        self.configure()
        if self.case == "stop":
            await self.stop_states()
            return
        if self.case == "churn":
            await self.churn_case()
            return
        await self.baseline()
        if self.pin.name in {"bun", "nextjs"}:
            await self.lexical_persistence(self.linked_root())
        else:
            await self.lexical_persistence()
            await self.symlink_root()
        if self.pin.name == "fastapi":
            await self.shallow(directory / "shallow")
        if self.pin.name == "nextjs":
            await self.source_bound()
        if self.pin.name == "bun":
            await self.lexical_restart()

    def configure(self, extra: str = "", root: Path | None = None) -> None:
        """Apply corpus server bounds while preserving source, lexical, and dependency defaults."""
        # Coverage replays the same reads under the existing case watchdog.
        # The release run owns the separate index, search and startup deadlines.
        if self.coverage_only:
            case = int(self.work_seconds())
            times = f'index = "{case}s"\nsearch = "{case}s"\n'
        else:
            times = f'index = "{int(READINESS_SECONDS)}s"\n'
        (root or self.root).joinpath("rift.toml").write_text(
            f'[server.timeouts]\n{times}[logs]\ncapture = "{LOG_FILTER}"\n{extra}',
            encoding="utf-8",
        )

    async def symbol_candidates(
        self, client: Client, *, minimum: int = SYMBOL_COUNT
    ) -> list[JsonObject]:
        """Collect complete exact-path results for the existing physical sample.

        The test supplies fixture paths for two languages and exhausts the optional
        language sample. It also checks continuation of one batched query. The
        owning corpus run checks actual declarations.

        >>> from types import SimpleNamespace
        >>> from typing import cast
        >>> from unittest.mock import AsyncMock, patch
        >>> def term(value, datatype="string"):
        ...     return {"type": "literal", "value": str(value), "datatype": "http://www.w3.org/2001/XMLSchema#" + datatype}
        >>> rows = [{**{key: term(value) for key, value in {"name": f"entry{index}", "kind": "function", "language": "typescript", "path": "src/test.ts"}.items()}, "start": term(index * 2, "integer"), "end": term(index * 2 + 1, "integer"), "symbol": {"type": "iri", "value": f"urn:fixture:sample:{index}"}} for index in range(SYMBOL_COUNT)]
        >>> def answer(bindings, page):
        ...     return {"answer": {"result": "bindings", "variables": ["slot", *rows[0]], "bindings": [{**row, "slot": term(0, "integer")} for row in bindings]}, "page": page, "pages": 2, "total": 200}
        >>> languages = [{"language": language, "enabled": True, "syntax": True, "include": ["**"]} for language in ("rust", "typescript", "typescript:tsx", "markdown")]
        >>> orientation = {"languages": languages}
        >>> client = SimpleNamespace(resource=AsyncMock(return_value=orientation), call=AsyncMock(side_effect=[answer(rows[:100], 1), answer(rows[100:], 2)]))
        >>> sample = Corpus(cast(Pin, SimpleNamespace(name="nextjs")), Path("rift"), Path("report"))
        >>> with patch.object(sample, "visible_paths", return_value=["src/test.ts", "src/ztest.tsx"]):
        ...     selected = asyncio.run(sample.symbol_candidates(cast(Client, client)))
        >>> len(selected), client.call.await_count, client.resource.await_count
        (200, 2, 1)
        >>> all(literal(row, "path") == "src/test.ts" for row in selected)
        True
        >>> client.call.await_args_list[0].args[1]["query"].count("SERVICE :search")
        2
        >>> client.call.await_args_list[1].args[1]["page"] == 2
        True
        """
        languages = SAMPLE_LANGUAGES[self.pin.name]

        async def read(path: str, query: str = "test") -> list[JsonObject]:
            answer = await settled_local(
                client,
                "search",
                retrieval_request(sample_path_request(path, query), SAMPLE_COLUMNS),
                seconds=self.preparation_seconds,
            )
            warnings(answer)
            found = bindings(answer)
            require(
                all(literal(hit, "path") == path for hit in found),
                "literal sample path matched another file",
            )
            return found

        pool: list[JsonObject] = []
        represented: set[str] = set()
        orientation = await client.resource("rift://map")
        configured = objects(orientation, "languages")
        # Sample Git paths independently of which declarations the map ranks.
        groups = sample_paths(
            self.visible_paths(
                lambda path: Path(path).suffix in SAMPLE_LANGUAGE_BY_SUFFIX
            )
        )
        for language in languages:
            matching = [row for row in configured if row.get("language") == language]
            require(len(matching) == 1, f"map lost language {language}")
            row = matching[0]
            require(
                row.get("enabled") is True and row.get("syntax") is True,
                f"map does not serve syntax for {language}",
            )
            require(
                bool(array_value(row.get("include"), "language include patterns")),
                f"map lost include patterns for {language}",
            )
        anchor = (
            {
                "bun": "rift://symbol/rust/bun_bundler/defines#const_default_define_value/TEST",
                "fastapi": "rift://symbol/python/fastapi/routing#APIRouter",
            }.get(self.pin.name)
            if minimum == SYMBOL_COUNT
            else None
        )
        if anchor is not None:
            detail = await client.call("symbols", {"symbol": symbol_address(anchor)})
            sources = symbol_sources(detail, symbol_address(anchor))
            require(bool(sources), "canonical sample anchor was not found")
            paths = {
                path for language in languages for path in groups.get(language, [])
            }
            for source in sources:
                path, _start, _end = source_range(source)
                require(
                    path in paths, "anchor declaration is outside literal fixture paths"
                )
                added = await read(path, urlsplit(anchor).fragment.rsplit("/", 1)[-1])
                pool.extend(added)
                if added:
                    represented.update(
                        language
                        for language in languages
                        if path in groups.get(language, [])
                    )
            require(
                anchor in symbol_pool(pool),
                "scoped search lost the canonical sample anchor",
            )
        preferred: dict[str, int] = {}
        if minimum == SYMBOL_COUNT:
            paths = {"bun": BUN_SAMPLE_PATHS, "nextjs": NEXTJS_SAMPLE_PATHS}.get(
                self.pin.name, ()
            )
            preferred = {path: index for index, path in enumerate(paths)}
        pending = {
            language: iter(
                sorted(
                    groups.get(language, []),
                    key=lambda path: (
                        preferred.get(path, len(preferred)),
                        "test" not in path.lower(),
                        path,
                    ),
                )
            )
            for language in languages
        }

        def rounds() -> Iterator[tuple[list[tuple[str, str]], frozenset[str]]]:
            exhausted: set[str] = set()
            seen: set[str] = set()
            while len(exhausted) < len(languages):
                paths: list[tuple[str, str]] = []
                for language in languages:
                    if language in exhausted:
                        continue
                    path = next(pending[language], None)
                    if path is None:
                        exhausted.add(language)
                    elif path not in seen:
                        seen.add(path)
                        paths.append((language, path))
                yield paths, frozenset(exhausted)

        def enough(exhausted: frozenset[str]) -> bool:
            counts = language_counts(pool)
            return len(declaration_pool(pool)) >= minimum and (
                minimum != SYMBOL_COUNT
                or REQUIRED_LANGUAGES[self.pin.name].issubset(counts)
                and bool(symbol_pool(pool))
                and set(languages).issubset(represented | exhausted)
            )

        if enough(frozenset()):
            return pool
        grouped = minimum == SYMBOL_COUNT and self.pin.name in {"nextjs", "bun"}
        parallel = grouped and self.pin.name == "nextjs"
        batches = batched(rounds(), 2 if grouped else 1)

        async def read_batch(
            batch: Sequence[tuple[list[tuple[str, str]], frozenset[str]]],
        ) -> list[list[JsonObject]]:
            paths = [path for paths, _ in batch for _, path in paths]
            if grouped and len(paths) > 1:
                return await read_sample_paths(
                    client, paths, seconds=self.preparation_seconds
                )
            return [await read(path) for path in paths]

        # The original language rounds decide the sample, even when the next query
        # starts early. A speculative read's result cannot add paths to that sample.
        batch = next(batches, ())
        pending_read = (
            asyncio.create_task(read_batch(batch)) if parallel and batch else None
        )
        try:
            while batch:
                current_read = pending_read
                following = next(batches, ())
                pending_read = (
                    asyncio.create_task(read_batch(following))
                    if parallel and following
                    else None
                )
                result = iter(
                    await current_read
                    if current_read is not None
                    else await read_batch(batch)
                )
                for paths, exhausted in batch:
                    for language, _ in paths:
                        added = next(result)
                        pool.extend(added)
                        if added:
                            represented.add(language)
                    if enough(exhausted):
                        return pool
                batch = following
        finally:
            if pending_read is not None:
                pending_read.cancel()
                await asyncio.gather(pending_read, return_exceptions=True)
        raise AssertionError(f"fixture sample has fewer than {minimum} declarations")

    async def baseline(self) -> None:
        with self.server() as server:
            async with server.connect(self.preparation_seconds) as client:
                await await_startup_publication(
                    server, seconds=self.preparation_seconds
                )
                if path := self.pin.unparsed_path:
                    # Later map pages can displace the startup warning from the log.
                    found = await observed(
                        server, "index", lambda rows: bool(build_records(rows, path))
                    )
                    held_unparsed_records(found, path)
                candidates = await self.symbol_candidates(client)
                require(
                    len(candidates) >= SYMBOL_COUNT,
                    f"{self.pin.name}: fewer than {SYMBOL_COUNT} symbols",
                )
                self.record("publication", symbols=len(candidates))
                workspace_map = await client.resource("rift://map")
                ranked = await check_map_pages(client, workspace_map, complete=False)
                await self.dependencies(server)
                if self.pin.name == "fastapi":
                    packages = objects(workspace_map, "packages")
                    require(
                        any(package.get("manager") == "pypi" for package in packages),
                        "uv.lock produced no pypi packages",
                    )
                    await self.class_history(client, server, depth=50)
                await self.symbols(client, candidates)
                await self.oversized(client, server)
                await self.unparsed(client, server)
                if self.pin.name == "nextjs":
                    await self.symlinks(client, workspace_map, ranked)
                no_failed_builds(await logged(server, "index"))
            self.stop(server)
            self.record(
                "stop", state="idle", process_gone=server.process.poll() is not None
            )

    async def dependencies(self, server: Server) -> None:
        """Check the resolver's input count against the independently visible paths."""
        collector = self.telemetry
        if collector is None:
            raise AssertionError("dependency checks require the case collector")
        # Export and local persistence have independent queues. A burst of
        # diagnostics can fill the local queue before the span closes.
        process = (PID_KEY, str(server.process.pid))
        async with asyncio.timeout(OBSERVATION_SECONDS):
            while True:
                await asyncio.to_thread(collector.settle)
                # Read whole exports, including any that arrived after settle.
                with collector.logs.lock:
                    require(
                        not self.dependency_logs.dropped.logs,
                        "the collector lost dependency records",
                    )
                    entries = self.dependency_logs.between(None, None)
                found = [
                    entry
                    for entry in entries
                    if process in entry.resource
                    and ("component", "dependency") in entry.attributes
                ]
                passes = [
                    dict(entry.attributes)
                    for entry in found
                    if entry.body == CONTEXT_SPAN
                    and ("operation", CONTEXT_SPAN) in entry.attributes
                    and ("span", "closed") in entry.attributes
                ]
                if passes:
                    break
                await asyncio.sleep(POLL_SECONDS)
        require(
            len(passes) == 1, f"startup read the dependency context {len(passes)} times"
        )
        fields = passes[0]
        require(
            {"entries", "degraded"}.issubset(fields),
            "the dependency context lost named fields",
        )
        count = self.visible_manifests()
        observed_count = fields.get("package_manifests")
        require(
            observed_count == str(count),
            f"resolver read {observed_count} of {count} visible package.json manifests",
        )
        degraded = [
            dict(entry.attributes) for entry in found if entry.body == CONTEXT_DEGRADED
        ]
        for row in degraded:
            string_value(row.get("resolver"), "dependency resolver")
            string_value(row.get("reason"), "dependency reason")
        if self.pin.name == "fastapi":
            require(
                not degraded and fields["degraded"] == "false",
                f"the fastapi context reads manifests and lockfiles alone: {degraded}",
            )
        self.record(
            "manifests",
            raw=self.pin.measurement.package_json,
            visible=count,
            read=int(fields["package_manifests"]),
            resolvers=sorted({row["resolver"] for row in degraded}),
        )

    def visible_manifests(self) -> int:
        return len(self.visible_paths(lambda path: Path(path).name == "package.json"))

    def visible_paths(self, selected: Callable[[str], bool]) -> list[str]:
        """Find fixture paths using Git ignores and Rift's target-directory exclusion."""
        listing = git(
            self.root, "ls-files", "--cached", "--others", "--exclude-standard", "-z"
        ).output_bytes()
        paths = (path.decode() for path in listing.split(b"\0") if path)
        candidates = [path for path in paths if selected(path)]
        if not candidates:
            return []
        # --cached includes tracked ignored paths. --no-index makes check-ignore inspect them.
        encoded = b"".join(path.encode() + b"\0" for path in candidates)
        ignored = set(
            git(
                self.root,
                "-c",
                "core.excludesFile=" + os.devnull,
                "check-ignore",
                "--no-index",
                "--stdin",
                "-z",
            )
            .with_input(encoded)
            .with_accepted(0, 1)
            .output_bytes()
            .split(b"\0")
        )
        return [
            path
            for path in candidates
            if path.encode() not in ignored
            and "target" not in Path(path).parts
            and not (self.root / path).is_symlink()
        ]

    async def oversized(self, client: Client, server: Server) -> None:
        """Search the pinned oversized file past its first chunk under the default `split`.

        The file is past `[search.text] max_chunk`, so the index holds its text as chunks.
        A token that first occurs past the first chunk answers only from a later one.
        """
        if not self.pin.oversized_path:
            return
        path = self.pin.oversized_path
        data = (self.root / path).read_bytes()
        require(
            len(data) == self.pin.oversized_bytes, f"{path}: pinned byte count changed"
        )
        token, offset = token_past_chunk(data)
        started = datetime.now(UTC)
        answer = await settled_pattern(
            client,
            {
                "pattern": token,
                "target": "file",
                "paths": {"include": [path]},
                "max_results": 1,
            },
        )
        ended = datetime.now(UTC)
        chunked_answer(answer, path, len(data), offset)
        named = chunked_warnings(await pattern_warnings(server, started, ended), path)
        if self.pin.name == "bun":
            orientation = await client.resource("rift://map")
            claimed = [
                row
                for row in objects(orientation, "languages")
                if row.get("language") == "c"
            ]
            require(
                len(claimed) == 1
                and claimed[0].get("enabled") is True
                and claimed[0].get("syntax") is True,
                "Bun's pinned C source must have an enabled syntax provider",
            )
            require(not named, f"{path}: named by {named}, expected no answer warning")
            # This declaration is near the end of the pinned file, past the first part.
            name = "stmtBestIndex"
            symbols = await settled_local(
                client,
                "search",
                retrieval_request(sample_path_request(path, name), SAMPLE_COLUMNS),
            )
            warnings(symbols)
            require(
                any(
                    literal(hit, "path") == path
                    and literal(hit, "name") == name
                    and int(literal(hit, "start")) > SYNTAX_FILE_BYTES
                    for hit in bindings(symbols)
                ),
                f"{path}: missing {name} beyond the first syntax part",
            )
        else:
            require(
                not named, f"{path}: named by {named} although split holds it whole"
            )
        self.record(
            "oversized", path=path, bytes=len(data), pattern=token, offset=offset
        )

    async def unparsed(self, client: Client, server: Server) -> None:
        """The file over the declaration budget stays searchable through its last line."""
        if not self.pin.unparsed_path:
            return
        path = self.pin.unparsed_path
        data = (self.root / path).read_bytes()
        require(
            len(data) == self.pin.unparsed_bytes, f"{path}: pinned byte count changed"
        )
        pattern, offset = last_line_pattern(data)
        started = datetime.now(UTC)
        answer = await settled_pattern(
            client,
            {
                "pattern": pattern,
                "target": "file",
                "paths": {"include": [path]},
                "max_results": 1,
            },
        )
        ended = datetime.now(UTC)
        chunked_answer(answer, path, len(data), offset)
        named = chunked_warnings(await pattern_warnings(server, started, ended), path)
        require(not named, f"{path}: named by {named}, expected no answer warning")
        self.record(
            "unparsed", path=path, bytes=len(data), pattern=pattern, offset=offset
        )

    async def symbols(self, client: Client, candidates: list[JsonObject]) -> None:
        """Check 200 physical declarations and every sampled established identity."""
        initial = language_counts(candidates)
        pool = list(candidates)
        selected = sample_symbols(
            pool, SYMBOL_COUNT, SEED, REQUIRED_LANGUAGES[self.pin.name]
        )
        canonical = symbol_pool(pool)
        require(bool(canonical), "symbol pool has no established canonical identities")
        anchor = min(canonical)
        if self.pin.name == "bun":
            anchor = (
                "rift://symbol/rust/bun_bundler/defines#const_default_define_value/TEST"
            )
            require(
                anchor in canonical,
                "Bun lost its established Rust TEST identity",
            )
        elif self.pin.name == "fastapi":
            anchor = "rift://symbol/python/fastapi/routing#APIRouter"
            require(
                anchor in canonical, "FastAPI lost its established APIRouter identity"
            )
        anchor_hit = canonical[anchor]
        anchor_language = literal(anchor_hit, "language")
        if anchor_hit not in selected:
            position = next(
                index
                for index, hit in enumerate(selected)
                if literal(hit, "language") == anchor_language
            )
            selected[position] = anchor_hit
        details: list[Json] = []
        for hit in selected:
            details.append(
                {
                    "identity": optional_iri(hit, "symbol"),
                    "language": literal(hit, "language"),
                    "path": literal(hit, "path"),
                    "range": {
                        "start": int(literal(hit, "start")),
                        "end": int(literal(hit, "end")),
                    },
                }
            )
        self.record(
            "identity_languages",
            initial=initial,
            pool=language_counts(pool),
            sample=language_counts(selected),
            selected=details,
        )
        identities: set[str] = set()

        async def verify(hit: JsonObject) -> int:
            identity = optional_iri(hit, "symbol")
            if identity is not None:
                identity = string_value(identity, "symbol FQDN")
                require(
                    identity not in identities,
                    f"duplicate sampled identity: {identity}",
                )
                identities.add(identity)
            unit = literal(hit, "path")
            path = self.root / unit
            start, end = (
                int(literal(hit, "start")),
                int(literal(hit, "end")),
            )
            content = path.read_bytes()
            require(0 <= start < end <= len(content), "symbol range exceeds source")
            require(
                literal(hit, "source").encode() == content[start:end],
                f"search source disagrees with captured bytes at {path}:{start}-{end}",
            )
            if identity is not None:
                await self.require_symbol_item(
                    client, identity, unit, start, end, content, path
                )
            require(path.read_bytes() == content, f"read changed {path}")
            return 0

        beyond = 0
        if self.pin.name in {"nextjs", "bun"}:
            # Each read validates the full tree. Two independent reads can use the
            # server's worker pool while the corpus leaves the checkout unchanged.
            for pair in batched(selected, 2):
                async with asyncio.TaskGroup() as group:
                    reads = [group.create_task(verify(hit)) for hit in pair]
                beyond += sum(read.result() for read in reads)
        else:
            for hit in selected:
                beyond += await verify(hit)
        self.record(
            "identities",
            count=len(identities),
            seed=SEED,
            raw_beyond_first_page=beyond,
        )

    @staticmethod
    def require_syntax_sources(
        elements: list[JsonObject], unit: str, content: bytes, path: Path
    ) -> None:
        """Require each element of the file at project path `unit` to carry its bytes."""
        for element in elements:
            if unit_path(element) != unit:
                continue
            element_span = object_value(element.get("range"), "element range")
            element_start = number(element_span.get("start"), "element start")
            element_end = number(element_span.get("end"), "element end")
            require(
                0 <= element_start <= element_end <= len(content),
                "element range exceeds source",
            )
            excerpt = element.get("source")
            require(
                isinstance(excerpt, str)
                and excerpt.encode() == content[element_start:element_end],
                f"element source disagrees with captured bytes at {path}:{element_start}-{element_end}",
            )

    async def require_symbol_item(
        self,
        client: Client,
        identity: str,
        unit: str,
        start: int,
        end: int,
        content: bytes,
        path: Path,
    ) -> None:
        """Require the source address, resource bytes and every syntax page for the sampled source."""
        address = symbol_address(identity)
        # Search includes decorators in the excerpt. The address of the
        # declaration can start later, but must end at the same byte.
        candidates: set[tuple[int, str]] = set()
        page = 1
        while True:
            listed = await client.call(
                "symbols", {"symbol": address, "include": [], "page": page}
            )
            for candidate in symbol_sources(listed, address):
                file, first, last = source_range(candidate)
                if file == unit and start <= first and last == end:
                    candidates.add(
                        (first, string_value(candidate.get("source"), "source address"))
                    )
            if page >= number(only_symbol(listed).get("pages"), "source pages"):
                break
            page += 1
        require(
            len(candidates) == 1, f"expected one declaration at {path}:{start}-{end}"
        )
        declaration_start, uri = candidates.pop()
        exact = await client.call("symbols", {"symbol": address, "source": uri})
        warnings(exact)
        sources = symbol_sources(exact, address)
        require(bool(sources), "symbols omitted sampled declaration")
        require(
            all(
                source.get("source") == uri
                and source_range(source) == (unit, declaration_start, end)
                for source in sources
            ),
            "symbols changed sampled range",
        )
        for source in sources:
            data = await client.source(
                string_value(source.get("source"), "source address")
            )
            require(
                data == content[declaration_start:end],
                f"symbol resource disagrees with captured bytes at {path}:{declaration_start}-{end}",
            )
        arguments: JsonObject = {
            # A single declaration can have hundreds of syntax elements.
            "max_results": 100,
            "query": f"SELECT ?index ?unit ?start ?end ?source {{ ?element a :SyntaxElement; "
            f":of <{identity}>; :index ?index; :source ?source; "
            ":range [ :unit ?unit; :start ?start; :end ?end ] } ORDER BY ?unit ?start ?index",
        }
        found = False
        selected_context = selected_pages = None
        for _ in range(CONTRIBUTION_PAGES_MAX):
            answer = await client.call("search", arguments)
            require(
                not answer.get("warnings"), "sampled syntax requires complete coverage"
            )
            elements = syntax_elements(answer)
            self.require_syntax_sources(elements, unit, content, path)
            found |= any(
                element.get("index") == 0
                and unit_path(element) == unit
                and object_value(element.get("range"), "element range").get("end")
                == end
                for element in elements
            )
            page = number(answer.get("page"), "syntax page")
            pages = number(answer.get("pages"), "syntax pages")
            require(page == arguments.get("page", 1), "syntax page changed selection")
            context = object_value(answer.get("context"), "syntax context")
            require(selected_context in (None, context), "syntax pages changed context")
            require(selected_pages in (None, pages), "syntax pages changed page count")
            selected_context, selected_pages = context, pages
            if page >= pages:
                require(
                    found,
                    f"elements omitted sampled declaration: {identity} ending at {path}:{end}",
                )
                return
            arguments["page"] = page + 1
        require(
            False,
            f"sampled syntax exceeds page bound: {identity} ending at {path}:{end}",
        )

    async def lexical_persistence(self, link: Path | None = None) -> None:
        """Preserve unrelated lexical rows after external source creation and removal."""
        before = lexical_content(self.root)
        sizes = database_bytes(self.root)
        path = self.root / PROBE_PATH
        request: JsonObject = corpus_request(
            {
                "query": "corpus_probe",
                "target": "symbol",
                "paths": {"include": [PROBE_PATH]},
                "include": ["source"],
                "max_results": 5,
            }
        )
        with self.server(link) as server:
            async with server.connect(self.preparation_seconds) as client:
                await await_startup_publication(
                    server, client, seconds=self.preparation_seconds
                )
                if link is not None:
                    await self.require_linked_reads(client)
                path.write_bytes(PROBE_SOURCE.encode())
                await self.await_probe(True)
                answer = await settled_local(client, "search", request)
                hits = bindings(answer)
                require(
                    len(hits) == 1
                    and literal(hits[0], "path") == PROBE_PATH
                    and literal(hits[0], "source") == PROBE_SOURCE.rstrip("\n"),
                    f"new source was absent from reads: {answer}",
                )
                require(
                    lexical_content(self.root) == before,
                    "source creation changed unrelated persisted lexical rows",
                )
                require(
                    path.read_bytes() == PROBE_SOURCE.encode(),
                    "source read changed probe bytes",
                )
                self.record(
                    "lexical_persistence", before=sizes, after=database_bytes(self.root)
                )
                path.unlink()
                await self.await_probe(False)
                answer = await settled_local(client, "search", request)
                require(
                    not bindings(answer), f"removed source remained indexed: {answer}"
                )
                require(
                    lexical_content(self.root) == before,
                    "source removal changed unrelated persisted lexical rows",
                )
                no_failed_builds(await logged(server, "index"))
            self.stop(server)

    async def await_probe(self, present: bool) -> None:
        """Wait for the lexical publication to reach `present` under one budget.

        The deadline drives the loop on its own. A separate iteration count of
        OBSERVATION_SECONDS / POLL_SECONDS is the same budget spelled twice, and the
        loop could never reach its last iteration inside it, so the count decided
        nothing and the failure it raised was unreachable.
        """
        deadline = time.monotonic() + OBSERVATION_SECONDS
        while time.monotonic() < deadline:
            if (probe_units(self.root) > 0) == present:
                return
            await asyncio.sleep(POLL_SECONDS)
        raise AssertionError(
            f"lexical probe publication never reached present={present} "
            f"within {OBSERVATION_SECONDS}s"
        )

    async def symlinks(
        self, client: Client, overview: JsonObject, ranked: set[str]
    ) -> None:
        workspace = map_paths(overview, ranked)
        paths = checkout_paths(
            self.root, string_value(overview.get("revision"), "map revision")
        )
        require(
            "package.json" in paths, "checkout lost the regular package.json control"
        )
        workspace.update(paths)
        control = await client.call(
            "search",
            corpus_request(
                {
                    "query": "next",
                    "paths": {"include": ["package.json"], "exclude": ["*/**"]},
                    "max_results": 100,
                }
            ),
        )
        control_hits = bindings(control)
        require(
            bool(control_hits)
            and all(literal(hit, "path") == "package.json" for hit in control_hits),
            "root-only selector lost the regular package.json control",
        )
        chain = "test/development/app-dir/hmr-symlink/app/symlink-chain/page.tsx"
        chain_path = self.root / chain
        require(
            (chain_path.parent / chain_path.readlink()).is_symlink(),
            "nextjs pinned chain must point to another symlink",
        )
        for path in ("readme.md", chain):
            await self.symlink_refused(client, path, workspace)
        self.record(
            "symlinks",
            search=0,
            paths=["readme.md", chain],
            control="package.json",
            control_hits=len(control_hits),
        )

    async def symlink_refused(
        self, client: Client, path: str, workspace: set[str]
    ) -> None:
        require((self.root / path).is_symlink(), f"{path}: pinned symlink is absent")
        selector: JsonObject = {"include": [path]}
        if "/" not in path:
            selector["exclude"] = ["*/**"]
        answer = await client.call(
            "search", corpus_request({"query": "next", "paths": selector})
        )
        require(
            not bindings(answer),
            f"search indexed symlink {path}: {answer}",
        )
        require(
            path not in workspace, f"map or published checkout lists symlink {path}"
        )
        # A logical module need not spell its file path. Check the physical
        # path in the published index as well.
        require(lexical_unit_count(self.root, path) == 0, f"indexed symlink {path}")

    async def churn_case(self) -> None:
        """Run sustained reads and edits in their own required bounded case."""
        directory = self.root / "rift_corpus_probe"
        directory.mkdir()
        manifest = directory / "Cargo.toml"
        probe = directory / PROBE_PATH
        try:
            manifest.write_text(
                '[package]\nname = "rift_corpus_probe"\nversion = "1.0.0"\n'
                f'[lib]\npath = "{PROBE_PATH}"\n[workspace]\n',
                encoding="utf-8",
            )
            probe.write_text(churn_source(0), encoding="utf-8")
            started_at = datetime.now(UTC)
            with self.server() as server:
                async with server.connect(self.preparation_seconds) as client:
                    await await_startup_publication(
                        server, seconds=self.preparation_seconds
                    )
                    # Churn measures steady reads under edits; the first lexical commit
                    # seeds a Git corpus's repository index and settles before it starts.
                    await await_lexical_settled(
                        server, seconds=self.preparation_seconds
                    )
                    await self.churn(
                        client, server, probe.relative_to(self.root).as_posix()
                    )
                    await check_churn_builds(server, started_at)
                self.stop(server)
                self.record("stop", state="after_churn", process_gone=True)
        finally:
            probe.unlink(missing_ok=True)
            manifest.unlink(missing_ok=True)
            directory.rmdir()

    async def churn(self, client: Client, server: Server, probe_path: str) -> None:
        """Read complete source revisions while external writes continue every two seconds.

        No read answers with a write older than the last one before the read began.
        """
        path = self.root / probe_path
        requests = {name: dict(request) for name, request in CHURN_REQUESTS.items()}
        sources = [churn_source(0).rstrip("\n")]
        written = [time.monotonic()]
        timings: dict[str, list[float]] = {name: [] for name in CHURN_REQUESTS}
        overlaps = 0
        converging = False
        last_write_at = datetime.now(UTC)

        def write(edit: int) -> None:
            nonlocal last_write_at
            source = churn_source(edit)
            last_write_at = datetime.now(UTC)
            path.write_text(source, encoding="utf-8")
            sources.append(source.rstrip("\n"))
            written.append(time.monotonic())

        async def writer() -> None:
            for edit in range(1, int(self.work_seconds()) // 2):
                await asyncio.sleep(2.0)
                write(edit)

        async def read(name: str, identity: str | None) -> tuple[str, int]:
            nonlocal overlaps
            before = len(sources)
            # First reads and convergence can wait for a publication. Keep the shorter
            # budget for steady reads while the writer is running.
            first = not timings[name]
            budget = READ_SECONDS if first or converging else STEADY_READ_SECONDS
            started = time.monotonic()
            revision: int | None = None
            try:
                async with gate_deadline(f"churn {name}", budget):
                    answer = await read_settled_local(
                        client,
                        CHURN_TOOLS.get(name, name),
                        requests[name],
                        seconds=budget,
                        poll_seconds=POLL_SECONDS,
                        selection="current",
                    )
                    source_bytes = None
                    if name == "symbols":
                        selected_sources = symbol_sources(
                            answer,
                            symbol_address(string_value(identity, "probe owner")),
                        )
                        require(len(selected_sources) == 1, "symbols lost probe source")
                        source_bytes = await client.source(
                            string_value(
                                selected_sources[0].get("source"), "source address"
                            )
                        )
                found, source = churn_answer(
                    name, answer, sources, identity, probe_path, source_bytes
                )
                revision = sources.index(source)
                # A read answers from the tree as it stood when the read began, or fails.
                require(
                    revision >= before - 1,
                    f"{name} answered with write {revision}, "
                    f"but write {before - 1} was on disk before the read began",
                )
                return found, revision
            finally:
                elapsed = time.monotonic() - started
                timings[name].append(elapsed)
                changed = len(sources) - before
                overlaps += changed
                self.record(
                    "churn_read",
                    tool=name,
                    seconds=elapsed,
                    deadline_seconds=budget,
                    first=first,
                    writes=changed,
                    source_revision=revision,
                    source_revision_at_start=before - 1,
                    # The age of the newest write when the read began, and the loop the
                    # read ran in: a read that outlasts its deadline leaves no answer, so
                    # these say which write the server still owed a publication for.
                    seconds_since_write=started - written[before - 1],
                    convergence=converging,
                )

        task: asyncio.Task[None] | None = None
        try:
            identity, _revision = await read("symbols", CHURN_PROBE_ID)
            task = asyncio.create_task(writer())
            reads = 0
            tools = tuple(CHURN_REQUESTS)
            pressure_calls = {name: 0 for name in tools}
            async with gate_deadline(
                "corpus churn", self.work_seconds() - CONVERGENCE_SECONDS
            ):
                while reads < READ_COUNT or overlaps < 2:
                    name = tools[reads % len(tools)]
                    await read(name, identity)
                    pressure_calls[name] += 1
                    reads += 1
                    if task.done():
                        await task
                        raise AssertionError("churn writer ended before reads")
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
            final = [sources[-1]]
            converging = True
            convergence = time.monotonic()
            async with gate_deadline("churn final source", CONVERGENCE_SECONDS):
                # Give the final rebuild time inside the convergence budget before
                # spending a public read's shorter bound on validating the source.
                await await_filesystem_publication(server, last_write_at)
                for name in ("symbols", "search"):
                    while True:
                        _identity, revision = await read(name, identity)
                        if revision == len(sources) - 1:
                            break
                        await asyncio.sleep(POLL_SECONDS)
            self.record(
                "churn_convergence",
                seconds=time.monotonic() - convergence,
                source_revision=len(sources) - 1,
            )
            require(
                path.read_text(encoding="utf-8").rstrip("\n") == final[0],
                "reads changed probe source",
            )
            self.record(
                "churn",
                reads=reads,
                pressure_calls=pressure_calls,
                edits=len(sources),
                overlapping_writes=overlaps,
                read_seconds_max=READ_SECONDS,
                steady_read_seconds_max=STEADY_READ_SECONDS,
                latency={
                    name: {
                        "calls": len(values),
                        "first_seconds": values[0],
                        "maximum_seconds": max(values),
                    }
                    for name, values in timings.items()
                },
                final_source=final[0],
                temporarily_unavailable=0,
            )
        finally:
            if task is not None:
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
            path.unlink(missing_ok=True)

    def linked_root(self) -> Path:
        link = self.root.parent / "linked-workspace"
        link.symlink_to(self.root, target_is_directory=True)
        return link

    async def require_linked_reads(self, client: Client) -> None:
        anchors = {
            "bun": (
                "rift://symbol/rust/bun_bundler/defines#const_default_define_value/TEST",
                "src/bundler/defines.rs",
            ),
            "nextjs": (
                "rift://symbol/rust/next_code_frame/tests#test_with_message",
                "crates/next-code-frame/src/tests.rs",
            ),
        }
        if self.pin.name in anchors:
            anchor, path = anchors[self.pin.name]
            exact = await client.call("symbols", {"symbol": symbol_address(anchor)})
            sources = symbol_sources(exact, symbol_address(anchor))
            declared = [
                source_range(source)
                for source in sources
                if source_range(source)[0] == path
            ]
            require(len(declared) == 1, "linked symbol lost its declaration path")
            _path, start, end = declared[0]
            source = self.root / path
            await self.require_symbol_item(
                client, anchor, path, start, end, source.read_bytes(), source
            )
        else:
            candidates = await self.symbol_candidates(client, minimum=1)
            require(bool(candidates), "symlink root has no search results")
        self.record("symlink_root", reads=True)

    async def symlink_root(self) -> None:
        with self.server(self.linked_root()) as server:
            async with server.connect(self.preparation_seconds) as client:
                await await_startup_publication(
                    server, client, seconds=self.preparation_seconds
                )
                await self.require_linked_reads(client)
                no_failed_builds(await logged(server, "index"))
            self.stop(server)

    async def shallow(self, root: Path) -> None:
        self.pin.checkout(root, depth=1)
        self.configure(root=root)
        with self.server(root) as server:
            async with server.connect(self.preparation_seconds) as client:
                await self.class_history(client, server, depth=1)
                no_failed_builds(await logged(server, "index"))
            self.stop(server)
        self.record("shallow_history", depth=1)

    async def class_history(
        self, client: Client, server: Server, *, depth: int
    ) -> None:
        """Check every history predicate and the project's own boundary warning."""
        application = "fastapi/applications.py"
        found = await settled_local(
            client,
            "search",
            corpus_request(
                {
                    "query": "FastAPI",
                    "target": "symbol",
                    "paths": {"include": [application]},
                    "max_results": 1000,
                }
            ),
            seconds=self.preparation_seconds,
        )
        selected = []
        for hit in bindings(found):
            if literal(hit, "name") == "FastAPI" and literal(hit, "kind") == "class":
                identity = iri(hit, "symbol")
                require(
                    identity.startswith("rift://symbol/python/"),
                    "class lost its canonical Python identity",
                )
                require(
                    literal(hit, "path") == application,
                    "class lost its original Python source path",
                )
                selected.append(hit)
        require(
            len(selected) == 1,
            "checkout must have one canonical FastAPI class",
        )
        hit = selected[0]
        identity = iri(hit, "symbol")
        require(
            identity == "rift://symbol/python/fastapi/applications#FastAPI",
            "class changed its identity",
        )
        change = "5429fed84e84e32672c25a953eca3429b841ce90"
        commits = (
            git(server.root, "rev-list", "--first-parent", "HEAD")
            .output_bytes()
            .decode()
            .splitlines()
        )
        require(len(commits) == depth, f"expected {depth} commits, saw {len(commits)}")
        for predicate in ("introducedIn", "changedIn", "removedIn"):
            expected = [change] if depth == 50 and predicate == "changedIn" else []
            answer = await settled_local(
                client,
                "search",
                {
                    "query": f"SELECT ?revision {{ <{identity}> :{predicate} ?revision . ?revision a :Revision }}"
                },
            )
            revisions = [literal(row, "revision") for row in bindings(answer)]
            require(
                revisions == expected
                and answer.get("total") == len(expected)
                and all(commit in commits for commit in revisions),
                f"{predicate} at depth {depth}: expected {expected}, received {answer}",
            )
        # Both pinned copies end at a Git shallow boundary, even the one
        # with enough commits to show the change.
        boundary = (
            git(server.root, "rev-parse", "--is-shallow-repository")
            .output_bytes()
            .strip()
        )
        require(boundary == b"true", "expected a shallow checkout")
        await observed(
            server,
            "history",
            lambda rows: any(
                row.operation == "history.read"
                and row.level == "WARN"
                and row.is_message("selected history evidence ended the timeline")
                for row in rows
            ),
        )
        self.record(
            "class_history",
            depth=depth,
            border=commits[-1],
            changes=[change] if depth == 50 else [],
        )

    async def source_bound(self) -> None:
        # https://github.com/volarized/rift/issues/495
        self.configure("[source]\nfiles = 20000\n")
        server = self.server()
        try:
            async with gate_deadline("source.files refusal", server.startup_seconds):
                server.start()
                async with server.connect(self.preparation_seconds) as client:
                    while True:
                        try:
                            answer = await client.call(
                                "search", CHURN_REQUESTS["search"]
                            )
                        except ToolFailure as error:
                            require(
                                error.code == "limit_exceeded"
                                and error.retry == "never",
                                f"source bound wrong refusal: {error}",
                            )
                            message = error.message
                            prefix = (
                                "workspace contains more files than its accepted limit of 20000: "
                                "field source.files, observed 20001, path "
                            )
                            action = "; reduce workspace files below 20000 and retry"
                            require(
                                message.startswith(prefix) and message.endswith(action),
                                f"source bound wrong message: {message}",
                            )
                            path = message[len(prefix) : -len(action)]
                            require(bool(path.strip()), "source bound omitted its path")
                            reported = Path(path).resolve()
                            root = self.root.resolve()
                            require(
                                reported != root and reported.is_relative_to(root),
                                f"source bound path is outside the workspace: {path}",
                            )
                            require(
                                error.limit
                                == FailureLimit("source.files", 20001, 20000),
                                f"source bound wrong limit: {error}",
                            )
                            require(
                                error.causes == [],
                                f"direct source bound has unexpected causes: {error.causes}",
                            )
                            break
                        raise AssertionError(
                            f"source.files overflow returned an answer: {answer}"
                        )
                    await observed(
                        server,
                        "index",
                        lambda rows: any(
                            row.is_message("index rebuild failed")
                            and row.fields("index rebuild failed").get("error_code")
                            == "limit_exceeded"
                            for row in rows
                        ),
                    )
                server.check_running()
                self.stop(server)
                self.record(
                    "source_bound", field="source.files", observed=20001, maximum=20000
                )
        finally:
            server.close()
            self.configure()

    async def lexical_restart(self) -> None:
        """A large lexical index survives restart and answers from the published tree."""
        before = lexical_unit_count(self.root)
        require(before > 20_000, f"expected over 20000 lexical units, found {before}")
        with self.server() as server:
            async with server.connect(self.preparation_seconds) as client:
                await await_startup_publication(
                    server, client, seconds=self.preparation_seconds
                )
                await await_lexical_settled(server, seconds=self.preparation_seconds)
                answer = await client.call(
                    "search",
                    {
                        "query": "SELECT (COUNT(*) AS ?matches) (COUNT(DISTINCT ?index) AS ?ranks) "
                        "(MIN(?index) AS ?first) (MAX(?index) AS ?last) "
                        '{ SERVICE :search { ?hit :query "test" . ?hit :index ?index } }'
                    },
                )
                (row,) = bindings(answer)
                matches = int(literal(row, "matches"))
                require(
                    matches > 20_000
                    and int(literal(row, "ranks")) == matches
                    and int(literal(row, "first")) == 0
                    and int(literal(row, "last")) == matches - 1,
                    f"expected over 20000 consecutive lexical matches: {row}",
                )
                after = lexical_unit_count(self.root)
                require(
                    after == before,
                    f"restart changed lexical units from {before} to {after}",
                )
                no_failed_builds(await logged(server, "index"))
            self.stop(server)
        self.record("lexical_restart", before=before, after=after, matches=matches)

    async def stop_states(self) -> None:
        with self.server() as server:
            async with server.connect(self.preparation_seconds) as client:
                # The idle stop needs a successful search. The snapshot and its
                # search rows share the same startup budget.
                await await_startup_publication(
                    server, seconds=self.preparation_seconds, searchable=True
                )
                await client.call(
                    "search", corpus_request({"query": "test", "max_results": 1})
                )
                no_failed_builds(await logged(server, "index"))
            self.stop(server)
        self.record("stop", state="idle", process_gone=True)
        await self.stop_during_rebuild()
        await self.stop_during_history_fill()

    async def stop_during_rebuild(self) -> None:
        """Observe filesystem rebuild output without a proxy that restarts a stopped server."""
        with self.server() as server:
            # Close the proxy before the edit so it cannot restart the stopped server.
            async with server.connect(self.preparation_seconds) as client:
                await await_startup_publication(
                    server, client, seconds=self.preparation_seconds
                )
            offset = len(server.read_log())
            (self.root / PROBE_PATH).write_text(PROBE_SOURCE)
            output = await observed_output(server, offset, "index capture started")
            await self.stop_observed(server, "rebuild", output)
        (self.root / PROBE_PATH).unlink(missing_ok=True)

    async def stop_during_history_fill(self) -> None:
        """Stop while a history store batch with pending commits has not finished.

        A fill analyzes only the commits the history store lacks, so the case first
        deletes the store the earlier servers filled, in the `.rift` folder of the common
        git directory: this server's fill then owes every commit its plan selects. The
        fill now waits for the first publication. Keep the server free of requests
        and check that publication before observing a pending batch.
        """
        common = git(self.root, "rev-parse", "--git-common-dir").output().strip()
        store = self.root / common / ".rift"
        if store.exists():
            shutil.rmtree(store)
        with self.server() as server:
            await await_startup_publication(server, seconds=self.preparation_seconds)
            output = await observed_state(
                server,
                0,
                "a history store batch with pending commits",
                lambda text: open_history_batch(text) is not None,
            )
            await self.stop_observed(server, "history", output)

    async def stop_observed(self, server: Server, operation: str, output: str) -> None:
        """Stop once `output` shows the operation started and not finished."""
        evidence = active_stdout(output, operation, None)
        await asyncio.to_thread(self.stop, server)
        self.record(
            "stop", state=f"mid_{operation}", stderr=evidence, process_gone=True
        )


async def observed_output(server: Server, offset: int, message: str) -> str:
    """Read owned output without waiting for the log store's database write turn."""
    return await observed_state(server, offset, message, lambda text: message in text)


async def observed_state(
    server: Server,
    offset: int,
    wanted: str,
    holds: Callable[[str], bool],
) -> str:
    """Read owned output until its complete records satisfy `holds`.

    The deadline alone bounds the loop, as in `Corpus.await_probe`, so a breach fails
    naming what the case waited for.
    """
    deadline = time.monotonic() + OBSERVATION_SECONDS
    while time.monotonic() < deadline:
        server.check_running()
        output = server.read_log()[offset:]
        if output.endswith("\n") and holds(output):
            return output
        await asyncio.sleep(POLL_SECONDS)
    raise AssertionError(
        f"required record never reached server output within {OBSERVATION_SECONDS}s: {wanted}"
    )


async def settled_local(
    client: Client,
    name: str,
    request: JsonObject,
    *,
    seconds: float = LOCAL_PREPARATION_SECONDS,
) -> JsonObject:
    """Retry typed current-read failures under the caller's existing deadline.

    Startup reads use the preparation time of the run. Captured selections use
    `read_settled_local` with its captured selection instead.
    """
    return await read_settled_local(
        client,
        name,
        request,
        seconds=seconds,
        poll_seconds=POLL_SECONDS,
        selection="current",
    )


async def await_startup_publication(
    server: Server,
    restart_client: Client | None = None,
    *,
    seconds: float,
    searchable: bool = False,
) -> None:
    """A stored workspace starts indexing on its first read."""
    async with gate_deadline(STARTUP_PUBLICATION, seconds):
        if restart_client is not None:
            await settled_local(
                restart_client, "search", {"query": "ASK {}"}, seconds=seconds
            )
        while True:
            server.check_running()
            output = server.read_log()
            if startup_published(output):
                break
            if server.output_cut(output):
                published = await logged(server, "index")
                if any(
                    row.operation == "index.publish"
                    and row.is_message("index snapshot published")
                    and row.label("trigger") == "startup"
                    for row in published
                ):
                    break
            await asyncio.sleep(POLL_SECONDS)
        if searchable:
            await await_lexical_settled(server, seconds=seconds)


async def await_lexical_settled(server: Server, *, seconds: float) -> None:
    """Wait for the server's first lexical commit to settle."""
    async with gate_deadline("lexical settle", seconds):
        while True:
            server.check_running()
            output = server.read_log()
            if "lexical commit settled" in output:
                return
            if server.output_cut(output) and any(
                row.operation == "search.commit"
                and row.is_message("lexical commit settled")
                and row.label("outcome") == "ok"
                for row in await logged(server, "search")
            ):
                return
            await asyncio.sleep(POLL_SECONDS)


async def await_filesystem_publication(server: Server, after: datetime) -> None:
    """Observe a publication after the last write within the caller's deadline."""
    while True:
        server.check_running()
        # Earlier rebuild records cannot witness publication of the final write.
        rows = await logged(server, "index", since=after)
        if any(
            row.time >= after
            and row.operation == "index.publish"
            and row.label("trigger") == "filesystem"
            and row.is_message("index snapshot published")
            for row in rows
        ):
            return
        await asyncio.sleep(POLL_SECONDS)


async def settled_pattern(client: Client, request: JsonObject) -> JsonObject:
    """Resend a current pattern search while its trigram index is preparing."""
    return await read_settled_local(
        client,
        "search",
        corpus_request(request),
        seconds=OBSERVATION_SECONDS,
        poll_seconds=POLL_SECONDS,
        selection="current",
    )


async def pattern_warnings(
    server: Server, started: datetime, ended: datetime
) -> list[JsonObject]:
    """Read diagnostics from the completed pattern request, including pending log writes."""

    def selected(rows: list[Line]) -> list[Line]:
        matching = [
            row
            for row in rows
            if started <= row.time <= ended and row.label("tool") == "search"
        ]
        completed = [
            row for row in matching if row.is_message("tool request completed")
        ]
        if not completed:
            return []
        request = completed[-1].label("req")
        return [row for row in matching if row.label("req") == request]

    def available(rows: list[Line]) -> bool:
        return bool(selected(rows))

    return logged_read_warnings(selected(await observed(server, "mcp", available)))


def objects(answer: JsonObject, key: str) -> list[JsonObject]:
    return [object_value(value, key) for value in array_value(answer.get(key), key)]


async def check_churn_builds(server: Server, started: datetime) -> None:
    """Check warnings and errors across the entire run in bounded, adjacent reads."""
    # The exclusive bound includes the current millisecond in the log store.
    ended = datetime.now(UTC) + timedelta(milliseconds=1)
    since = started
    while since < ended:
        until = min(since + timedelta(seconds=30), ended)
        # The CLI level selector matches one severity exactly.
        for level in ("warn", "error"):
            no_failed_builds(
                await logged(server, "index", since=since, until=until, level=level)
            )
        since = until


async def logged(
    server: Server,
    component: str,
    *,
    since: datetime | None = None,
    until: datetime | None = None,
    level: str | None = None,
) -> list[Line]:
    """Read persisted records through the bounded CLI command."""
    arguments = ["server", "logs", "--tail", "all", "--component", component]
    if since is not None:
        arguments.extend(["--since", since.isoformat(timespec="milliseconds")])
    if until is not None:
        arguments.extend(["--until", until.isoformat(timespec="milliseconds")])
    if level is not None:
        arguments.extend(["--level", level])
    text = await asyncio.to_thread(server.read_logs, arguments)
    return records(text)


def held_unparsed_records(found: list[Line], path: str) -> None:
    """Require the memory warning for the file kept as text.

    >>> from rift_dev.log_records import parse_line
    >>> path = "src/generated.js"
    >>> line = parse_line(f'2026-10-09 17:50:00.852Z INFO rift_index::workspace component=index operation=index.build path={path} reason="exceeds server.limits.memory"  file held unparsed in the index')
    >>> assert line is not None
    >>> held_unparsed_records([line], path)
    >>> held_unparsed_records([line], "other.js")
    Traceback (most recent call last):
    ...
    AssertionError: other.js: expected held unparsed build records alone, received []
    >>> wrong = parse_line(f'2026-10-09 17:50:00.852Z INFO rift_index::workspace component=index operation=index.build path={path} reason="file too large"  file held unparsed in the index')
    >>> assert wrong is not None
    >>> held_unparsed_records([wrong], path)
    Traceback (most recent call last):
    ...
    AssertionError: src/generated.js: refusal must name server.limits.memory
    """
    messages = build_records(found, path)
    require(
        bool(messages) and set(messages) == {HELD_UNPARSED_RECORD},
        f"{path}: expected held unparsed build records alone, received {messages}",
    )
    for row in found:
        if row.operation == "index.build" and row.label("path") == path:
            require(
                "server.limits.memory" in row.label("reason"),
                f"{path}: refusal must name server.limits.memory",
            )


async def observed(
    server: Server, component: str, predicate: Callable[[list[Line]], bool]
) -> list[Line]:
    """Wait for the log drain under one deadline, including CLI reads and polls."""
    async with asyncio.timeout(OBSERVATION_SECONDS):
        while True:
            found = await logged(server, component)
            if predicate(found):
                return found
            await asyncio.sleep(POLL_SECONDS)
