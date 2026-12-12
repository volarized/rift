"""Measure one-file edits through a supplied Rift binary on a pinned corpus."""

from __future__ import annotations

import asyncio
import json
import platform
import shutil
import sqlite3
import tempfile
import time
from collections import deque
from contextlib import ExitStack, closing
from dataclasses import asdict
from datetime import UTC, datetime
from pathlib import Path
from typing import Any, Literal, Self
from urllib.parse import quote

import psutil
from pydantic import BaseModel, ConfigDict, Field, model_validator

from rift_dev.check_corpus import CONTRIBUTION_PAGES_MAX
from rift_dev.check_corpus import Corpus as CorpusChecks
from rift_dev.commands import REPOSITORY, Command, Process
from rift_dev.corpus_assertions import (
    REPOSITORY_LIVE,
    checkout_generation,
    index_database,
    number,
    syntax_elements,
)
from rift_dev.corpus_cache import Pin, git, pins
from rift_dev.log_records import Line, lines
from rift_dev.machine import machine
from rift_dev.perf.stages import parse_stages, render_table, stage_table
from rift_dev.query import (
    QUERY_MAX_RESULTS,
    bindings,
    iri,
    literal,
    project_source_unit,
)
from rift_dev.rift_test_client import (
    Client,
    JsonObject,
    Server,
    ToolFailure,
    array_value,
    git_directories,
    object_value,
    only_symbol,
    require,
    string_value,
)

Corpus = Literal["bun", "fastapi"]
PATHS = {"bun": "bench/test/isolate/setup.ts", "fastapi": "fastapi/exceptions.py"}
LOG_FILTER = "rift=info,rift_mcp=debug,rift_server=debug,rift_index=info,rift_analysis=info,rift_history=info,rift_search=info"
CONFIGURATION = f'''[server]
readiness_timeout = "600s"
[logs]
capture = "{LOG_FILTER}"
stderr_limit = "64mb"
'''
LOG_READ_BYTES_MAX = 64 * 1024 * 1024


class EditOptions(BaseModel):
    """Validated measurement bounds; the binary is always supplied, never rebuilt."""

    model_config = ConfigDict(extra="forbid", frozen=True)
    corpus: Corpus
    binary: Path
    output: Path
    binary_commit: str | None = Field(default=None, pattern=r"^[0-9a-f]{40}$")
    steps: int = Field(default=3, ge=3, le=64)
    timeout_seconds: float = Field(default=120, gt=0, le=1200)
    startup_seconds: float = Field(default=900, gt=0, le=1200)
    run_seconds: float = Field(default=1800, gt=0, le=7200)
    sample_seconds: int = Field(default=30, ge=0, le=300)
    pre_sample_seconds: float = Field(default=4, gt=0, le=30)

    @model_validator(mode="after")
    def sample_covers_write(self) -> Self:
        if self.sample_seconds and self.sample_seconds <= self.pre_sample_seconds:
            raise ValueError("sample duration must exceed PRE_SAMPLE_SECONDS")
        return self

    def sample_command(self, pid: int) -> tuple[Command | None, Path, str]:
        """Select an optional platform profiler; timing uses the same path everywhere."""
        path = self.output.with_suffix(".sample.txt")
        if self.sample_seconds == 0:
            return None, path, "disabled"
        if platform.system() == "Darwin" and (program := shutil.which("sample")):
            command = Command(
                program, str(pid), str(self.sample_seconds), "1", "-file", path
            )
            return command, path, "sample"
        if (
            platform.system() == "Linux"
            and (program := shutil.which("perf"))
            and shutil.which("sleep")
        ):
            path = self.output.with_suffix(".perf.data")
            command = Command(
                program,
                "record",
                "-F",
                "99",
                "--call-graph",
                "dwarf,16384",
                "-p",
                str(pid),
                "-o",
                path,
                "--",
                "sleep",
                str(self.sample_seconds),
            )
            return command, path, "perf record"
        return None, path, "unavailable: no supported platform profiler found"


def host() -> dict[str, Any]:
    """Record load and capacity beside process CPU; no host names or environment dump."""
    memory = psutil.virtual_memory()
    return {
        "at": datetime.now(UTC).isoformat(),
        "load": list(psutil.getloadavg()),
        "cpu_percent": psutil.cpu_percent(interval=None),
        "available_memory_bytes": memory.available,
        "memory_percent": memory.percent,
        "swap_used_bytes": psutil.swap_memory().used,
    }


def log_since(path: Path, offset: int) -> str:
    with path.open("rb") as stream:
        stream.seek(offset)
        content = stream.read(LOG_READ_BYTES_MAX + 1)
    if len(content) > LOG_READ_BYTES_MAX:
        raise RuntimeError(
            "measurement log exceeded 64 MiB; reduce steps or log capture"
        )
    return content.decode("utf-8", errors="replace")


async def wait_publication(
    server: Server, offset: int, trigger: str
) -> tuple[int, Line]:
    """Observe a publication under the caller's deadline, not the transport's readiness."""
    cursor = offset
    partial = b""
    while True:
        server.check_running()
        try:
            with server.log_path.open("rb") as stream:
                stream.seek(cursor)
                chunk = stream.read(LOG_READ_BYTES_MAX + 1)
                cursor = stream.tell()
        except FileNotFoundError:
            chunk = b""
        if len(chunk) > LOG_READ_BYTES_MAX:
            raise RuntimeError("publication log exceeded 64 MiB")
        partial += chunk
        complete, separator, remainder = partial.rpartition(b"\n")
        if separator:
            partial = remainder
            for row in lines(complete.decode("utf-8", errors="replace")):
                if (
                    row.is_message("index snapshot published")
                    and row.label("trigger") == trigger
                ):
                    return time.perf_counter_ns(), row
        await asyncio.sleep(0.005)


def lexical_revision(root: Path) -> str:
    """Capture the ready workspace revision before the measured write."""
    database_path = index_database(root).as_uri() + "?mode=ro"
    with closing(sqlite3.connect(database_path, uri=True, timeout=0.1)) as database:
        database.execute("BEGIN")
        if git_directories(root) is not None:
            generation = checkout_generation(database, root)
            rows = database.execute(
                "SELECT g.revision FROM repo_generations g "
                "JOIN repo_lexical_ready ready ON ready.generation=g.id WHERE g.id=?",
                (generation,),
            ).fetchall()
        else:
            rows = database.execute(
                "SELECT tree_revision FROM lexical_index_state"
            ).fetchall()
    require(len(rows) == 1, "expected one ready workspace revision")
    return "rift://revision/tree/" + string_value(rows[0][0], "lexical revision")


def lexical_state(root: Path, marker: str, path: str) -> tuple[str, str] | None:
    """Observe the real FTS row and revision through a read-only connection."""
    database_path = index_database(root).as_uri() + "?mode=ro"
    with closing(sqlite3.connect(database_path, uri=True, timeout=0.1)) as database:
        database.execute("BEGIN")
        if git_directories(root) is not None:
            generation = checkout_generation(database, root)
            # Contentless FTS folds names; the declaration identity keeps the exact spelling.
            language = "python" if path.endswith(".py") else "typescript"
            identity = (
                f"rift://declaration/{language}/"
                + quote(path, safe="/!$&'()*+,;=:@")
                + "/"
                + quote(marker, safe="!$&'()*+,;=:@")
            )
            rows = database.execute(
                f"{REPOSITORY_LIVE} SELECT d.identity,g.revision FROM live "
                "JOIN repo_lexical_documents d ON d.projection=live.lexical "
                "JOIN repo_lexical_fts ON repo_lexical_fts.rowid=d.id "
                "JOIN repo_generations g ON g.id=?1 "
                "JOIN repo_lexical_ready ready ON ready.generation=g.id "
                "WHERE repo_lexical_fts MATCH ?2 AND live.path=?3 AND d.identity=?4",
                {
                    "1": generation,
                    "2": 'name : "' + marker + '"',
                    "3": path,
                    "4": identity,
                },
            ).fetchall()
            return (rows[0][0], rows[0][1]) if len(rows) == 1 else None
        rows = database.execute(
            "SELECT d.identity FROM lexical_documents_fts JOIN lexical_documents d "
            "ON d.id=lexical_documents_fts.rowid WHERE lexical_documents_fts MATCH ? AND d.path=? AND d.name=?",
            ('"' + marker + '"', path, marker),
        ).fetchall()
        revision = database.execute(
            "SELECT tree_revision FROM lexical_index_state"
        ).fetchone()
    if len(rows) == 1 and revision:
        return rows[0][0], revision[0]
    return None


async def wait_lexical(
    server: Server, marker: str, path: str
) -> tuple[int, tuple[str, str]]:
    while True:
        server.check_running()
        try:
            state = lexical_state(server.root, marker, path)
        except sqlite3.OperationalError as error:
            if "locked" not in str(error):
                raise
            state = None
        if state is not None:
            return time.perf_counter_ns(), state
        await asyncio.sleep(0.01)


def declaration(corpus: Corpus, step: int) -> tuple[str, bytes, str]:
    marker = f"lane_incr_probe_{step}"
    body = (
        f"\ndef {marker}():\n    return {step}\n"
        if corpus == "fastapi"
        else f"\nexport function {marker}() {{ return {step}; }}\n"
    )
    prefix = (
        "rift://symbol/local/~/python/fastapi/exceptions#"
        if corpus == "fastapi"
        else "rift://symbol/local/~/typescript/@file/"
        + quote(PATHS[corpus], safe="/._-!$&'()*+,;=:@")
        + "#"
    )
    return marker, body.encode(), prefix + marker


async def read_edit_syntax(
    client: Client,
    symbol: str,
    revision: str,
    path: str,
    content: bytes,
    start: int,
    end: int,
) -> dict[str, int]:
    """Acquire the complete edited contribution at the source read's revision."""
    arguments: JsonObject = {
        "query": f"SELECT (<{symbol}> AS ?symbol) ?index ?kind ?language ?source ?unit ?start ?end ?parent {{ "
        f"?element a :SyntaxElement; :of <{symbol}>; :index ?index; :kind ?kind; "
        ":language ?language; :source ?source; :range [ :unit ?unit; :start ?start; :end ?end ] "
        "OPTIONAL { ?element :parent ?parent_element . ?parent_element :index ?parent } } "
        "ORDER BY ?unit ?start ?index",
        "revision": revision,
        "max_results": QUERY_MAX_RESULTS,
    }
    selection = None
    parents: dict[int, int | None] = {}
    for page in range(1, CONTRIBUTION_PAGES_MAX + 1):
        arguments["page"] = page
        answer = await client.call("search", arguments)
        require(not answer.get("warnings"), "edited syntax requires complete coverage")
        require(answer.get("revision") == revision, "edited syntax changed revision")
        pagination = object_value(answer.get("pagination"), "syntax pagination")
        pages = number(pagination.get("pages"), "syntax pages")
        total = number(pagination.get("total"), "syntax total")
        require(pagination.get("page") == page, "edited syntax changed page")
        require(
            pagination.get("max_results") == QUERY_MAX_RESULTS
            and 1 <= page <= pages <= CONTRIBUTION_PAGES_MAX
            and pages == (total + QUERY_MAX_RESULTS - 1) // QUERY_MAX_RESULTS,
            "edited syntax exceeds page bound or changed selection",
        )
        require(selection in (None, (pages, total)), "edited syntax changed selection")
        selection = (pages, total)
        elements = syntax_elements(answer)
        rows = bindings(answer)
        require(
            len(rows) == min(QUERY_MAX_RESULTS, total - (page - 1) * QUERY_MAX_RESULTS),
            "edited syntax omitted page rows",
        )
        CorpusChecks.require_syntax_sources(elements, path, content, Path(path))
        for row, element in zip(rows, elements, strict=True):
            require(iri(row, "symbol") == symbol, "edited syntax changed symbol")
            require(
                element["unit"] == project_source_unit(path),
                "edited syntax changed document",
            )
            span = object_value(element["range"], "syntax range")
            require(
                start <= span["start"] <= span["end"] <= end,
                "edited syntax exceeds declaration scope",
            )
            require(bool(literal(row, "kind")), "edited syntax omitted kind")
            require(
                literal(row, "language")
                == ("python" if path.endswith(".py") else "typescript"),
                "edited syntax changed language",
            )
            index = number(element["index"], "syntax index")
            require(index not in parents, "edited syntax repeated index")
            parent = int(literal(row, "parent")) if "parent" in row else None
            parents[index] = parent
            if index == 0:
                require(
                    span == {"start": start, "end": end} and parent is None,
                    "edited syntax changed declaration root",
                )
        if page == pages:
            require(
                len(parents) == total > 1 and set(parents) == set(range(total)),
                "edited syntax omitted declaration elements",
            )
            require(
                all(
                    parent is not None and parent in parents and parent < index
                    for index, parent in parents.items()
                    if index
                ),
                "edited syntax omitted parent",
            )
            return {"syntax_pages": pages, "syntax_elements": total}
    raise AssertionError("edited syntax exceeds page bound")


async def read_edit(
    client: Client,
    symbol: str,
    marker: str,
    step: int,
    *,
    path: str,
    content: bytes,
    previous_revision: str,
) -> dict[str, Any]:
    attempts: deque[str] = deque(maxlen=64)
    attempt_count = 0
    while True:
        try:
            result = only_symbol(
                await client.call("symbols", {"fqdn": symbol, "max_results": 10})
            )
            require(
                not result.get("warnings"), "edited source requires complete coverage"
            )
            if "symbol_not_found" in result:
                missing = object_value(result["symbol_not_found"], "missing symbol")
                require(
                    set(result) == {"symbol_not_found", "revision"}
                    and set(missing) == {"fqdn", "message", "alternatives"}
                    and missing.get("fqdn") == symbol
                    and missing.get("message") == f"Symbol {symbol} not found."
                    and isinstance(missing.get("alternatives"), list)
                    and previous_revision is not None
                    and result.get("revision") == previous_revision,
                    f"edited symbol absence is not from the pre-write revision: {result}",
                )
                attempts.append(json.dumps(result, sort_keys=True))
                attempt_count += 1
                await asyncio.sleep(0.01)
                continue
            require(
                object_value(result.get("symbol"), "edited symbol").get("fqdn")
                == symbol,
                "edited source changed symbol",
            )
            revision = string_value(result.get("revision"), "edited revision")
            require(
                revision != previous_revision, "edited source did not advance revision"
            )
            declarations = array_value(result["declarations"], "symbol declarations")
            require(len(declarations) == 1, "edited source requires one declaration")
            pagination = object_value(result.get("pagination"), "source pagination")
            require(
                pagination.get("page")
                == pagination.get("pages")
                == pagination.get("total")
                == 1,
                "edited source omitted declaration pages",
            )
            declaration = object_value(declarations[0], "declaration")
            source = object_value(declaration.get("source"), "source")
            span = object_value(source.get("span"), "source span")
            require(
                span.get("unit") == project_source_unit(path)
                and declaration.get("path") == path
                and span.get("range") == declaration.get("range"),
                "edited source changed document or declaration scope",
            )
            extent = object_value(span.get("range"), "source range")
            start = number(extent.get("start"), "source start")
            end = number(extent.get("end"), "source end")
            text = string_value(source.get("text"), "source text")
            require(
                0 <= start < end <= len(content)
                and text.encode() == content[start:end]
                and marker in text
                and f"return {step}" in text,
                f"source read missed {marker}: {result}",
            )
            syntax = await read_edit_syntax(
                client, symbol, revision, path, content, start, end
            )
            return {
                "revision": revision,
                "warnings": result.get("warnings", []),
                "attempts": list(attempts),
                "retry_count": attempt_count,
                **syntax,
            }
        except ToolFailure as failure:
            attempts.append(failure.text)
            attempt_count += 1
            if failure.retry != "same_request":
                raise
            await asyncio.sleep(0.01)


class EditRun:
    """Own the disposable checkout, report, profiler and measured server."""

    def __init__(self, options: EditOptions, pin: Pin, root: Path) -> None:
        self.options = options
        self.pin = pin
        self.root = root
        self.path = root / PATHS[options.corpus]
        self.server = Server(
            options.binary,
            root,
            options.output.with_suffix(".server.log"),
            startup_seconds=options.startup_seconds,
            env={"RUST_LOG": LOG_FILTER, "NO_COLOR": "1"},
        )
        self.report: dict[str, Any] = {
            "corpus": options.corpus,
            "corpus_commit": pin.commit,
            "corpus_repository": pin.repository,
            "corpus_measurement": asdict(pin.measurement),
            "source_commit": git(REPOSITORY, "rev-parse", "HEAD").output().strip(),
            "version": Command(options.binary, "--version")
            .with_timeout(10)
            .output()
            .strip(),
            "binary": str(options.binary),
            "binary_commit": options.binary_commit,
            "binary_stat": {
                "size": options.binary.stat().st_size,
                "mtime_ns": options.binary.stat().st_mtime_ns,
            },
            "machine": machine(),
            "options": options.model_dump(mode="json"),
            "path": PATHS[options.corpus],
            "log": str(self.server.log_path),
            "host_before": host(),
            "sampling": {"status": "pending"},
            "edits": [],
        }

    def save(self) -> None:
        self.options.output.write_text(
            json.dumps(self.report, indent=2, default=lambda value: value.isoformat())
            + "\n",
            encoding="utf-8",
        )

    async def measure_edit(self, client: Client, original: bytes, step: int) -> None:
        options = self.options
        marker, body, symbol = declaration(options.corpus, step)
        offset = self.server.log_path.stat().st_size
        process = psutil.Process(self.server.process.pid)
        previous_revision = lexical_revision(self.root)
        before_host = host()
        cpu_before = process.cpu_times()
        rss_before = process.memory_info().rss
        written = datetime.now(UTC)
        started = time.perf_counter_ns()
        self.path.write_bytes(original + body)
        self.report["pending_edit"] = {
            "step": step,
            "previous_revision": previous_revision,
            "write": written.isoformat(),
            "offset": offset,
        }
        self.save()
        # Observers run beside the read, so read latency cannot delay their start.
        async with asyncio.TaskGroup() as tasks:
            publication = tasks.create_task(
                wait_publication(self.server, offset, "filesystem")
            )
            lexical = tasks.create_task(
                wait_lexical(self.server, marker, PATHS[options.corpus])
            )
            if options.corpus == "bun":
                # This corpus cannot prove TypeScript absence before publication.
                # Bind the exact projection first; the wait counts toward read latency.
                await lexical
            result = await read_edit(
                client,
                symbol,
                marker,
                step,
                path=PATHS[options.corpus],
                content=original + body,
                previous_revision=previous_revision,
            )
            read = time.perf_counter_ns()
        ended = time.perf_counter_ns()
        cpu_after = process.cpu_times()
        output = log_since(self.server.log_path, offset)
        publication_observed, published = publication.result()
        publications = [
            row
            for row in lines(output)
            if row.is_message("index snapshot published")
            and row.label("trigger") == "filesystem"
        ]
        stages = parse_stages(output)
        lexical_time, lexical_row = lexical.result()
        edit = {
            "step": step,
            "previous_revision": previous_revision,
            "marker": marker,
            "symbol": symbol,
            "write": written.isoformat(),
            "read_seconds": (read - started) / 1e9,
            "publication_seconds": (published.time - written).total_seconds(),
            "publication_observed_seconds": (publication_observed - started) / 1e9,
            "final_publication_seconds": (
                publications[-1].time - written
            ).total_seconds(),
            "publication_times": [
                (row.time - written).total_seconds() for row in publications
            ],
            "lexical_observed_seconds": (lexical_time - started) / 1e9,
            "lexical_identity": lexical_row[0],
            "lexical_revision": lexical_row[1],
            "cpu_seconds": cpu_after.user
            + cpu_after.system
            - cpu_before.user
            - cpu_before.system,
            "cpu_window_seconds": (ended - started) / 1e9,
            "rss_before": rss_before,
            "rss_after": process.memory_info().rss,
            "host_before": before_host,
            "host_after": host(),
            "stages": [asdict(stage) for stage in stages],
            "stage_table": [
                asdict(row) for row in stage_table(stages, written, published.time)
            ],
            "d18_pass": (read - started) <= 1_000_000_000
            and (publication_observed - started) <= 1_000_000_000,
            **result,
        }
        self.report["edits"].append(edit)
        self.report.pop("pending_edit", None)
        self.save()
        print(
            f"edit {step}: publication={edit['publication_seconds']:.6f}s final={edit['final_publication_seconds']:.6f}s read={edit['read_seconds']:.6f}s lexical={edit['lexical_observed_seconds']:.6f}s cpu={edit['cpu_seconds']:.6f}s D18={'PASS' if edit['d18_pass'] else 'FAIL'}",
            flush=True,
        )
        print(render_table(stage_table(stages, written, published.time)), flush=True)

    async def sample(self, stack: ExitStack) -> tuple[Process, float] | None:
        command, path, kind = self.options.sample_command(self.server.process.pid)
        sampling: dict[str, Any] = {"status": kind, "path": str(path)}
        self.report["sampling"] = sampling
        if command is None:
            print(f"sampling: {kind}", flush=True)
            return None
        log = stack.enter_context(path.with_suffix(path.suffix + ".log").open("wb"))
        process = stack.enter_context(command.spawn(log=log))
        started = time.perf_counter_ns()
        sampling.update(
            started=datetime.now(UTC).isoformat(),
            lead_seconds=self.options.pre_sample_seconds,
            command=command.argv,
        )
        await asyncio.sleep(self.options.pre_sample_seconds)
        if process.poll() is not None:
            self.report["sampling"]["status"] = (
                f"profiler exited before edit: {process.returncode}; see profiler log"
            )
            print(f"sampling: {self.report['sampling']['status']}", flush=True)
        return process, started / 1e9

    async def run(self) -> None:
        original = self.path.read_bytes()
        self.save()
        try:
            self.server.start(wait_for_publication=False)
            self.report["server_pid"] = self.server.process.pid
            async with self.server.connect(self.options.timeout_seconds) as client:
                async with asyncio.timeout(self.options.startup_seconds):
                    await wait_publication(self.server, 0, "startup")
                    while "lexical commit settled" not in self.server.read_log():
                        self.server.check_running()
                        await asyncio.sleep(0.1)
                with ExitStack() as stack:
                    sampler = await self.sample(stack)
                    for step in range(self.options.steps):
                        async with asyncio.timeout(self.options.timeout_seconds):
                            await self.measure_edit(client, original, step)
                    if sampler is not None:
                        process, started = sampler
                        remaining = max(
                            0.01,
                            self.options.sample_seconds
                            + 30
                            - (time.perf_counter() - started),
                        )
                        status = await asyncio.to_thread(process.wait, remaining)
                        self.report["sampling"]["exit_code"] = status
                        if status != 0:
                            self.report["sampling"]["status"] = (
                                "profiler failed; see profiler log"
                            )
        except BaseException as error:
            self.report["failure"] = repr(error)
            pending = self.report.get("pending_edit")
            if pending and self.server.log_path.exists():
                self.report["failed_edit_stages"] = [
                    asdict(stage)
                    for stage in parse_stages(
                        log_since(self.server.log_path, pending["offset"])
                    )
                ]
            raise
        finally:
            try:
                self.path.write_bytes(original)
            finally:
                try:
                    self.server.close()
                finally:
                    self.report["host_after"] = host()
                    self.save()


async def run(options: EditOptions) -> None:
    """Fetch the existing pin and remove the owned copy on success or failure."""
    options = options.model_copy(
        update={"binary": options.binary.resolve(), "output": options.output.resolve()}
    )
    if not options.binary.is_file():
        raise ValueError(
            "binary is missing; pass an existing release binary with --binary"
        )
    if options.output.exists():
        raise ValueError("report already exists; choose a new --output path")
    options.output.parent.mkdir(parents=True, exist_ok=True)
    pin = pins()[options.corpus]
    pin.sync()
    with tempfile.TemporaryDirectory(
        prefix=f"perf-{options.corpus}-", dir=options.output.parent
    ) as directory:
        root = Path(directory) / "checkout"
        pin.checkout(root)
        (root / "rift.toml").write_text(CONFIGURATION, encoding="utf-8")
        measurement = EditRun(options, pin, root)
        async with asyncio.timeout(options.run_seconds):
            await measurement.run()
    print(f"JSON: {options.output}", flush=True)
