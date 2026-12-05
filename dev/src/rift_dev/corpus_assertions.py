"""Fail-closed checks over corpus answers and persisted lexical content."""

from __future__ import annotations

import dataclasses
import hashlib
import json
import random
import re
import sqlite3
from contextlib import closing
from pathlib import Path
from urllib.parse import unquote

from rift_dev.log_records import Line, closes_span, lines, parse_line
from rift_dev.query import bindings, iri, literal, project_source_unit
from rift_dev.rift_test_client import (
    Json,
    JsonObject,
    array_value,
    object_value,
    only_symbol,
    require,
    string_value,
)

SYMBOL_COUNT = 200
SYMBOL_POOL_MAX = 4000
READ_COUNT = 50
SOURCE_WARNINGS_MAX = 8
LEXICAL_UNITS_MAX = 1_000_000
LEXICAL_BYTES_MAX = 512 * 1024 * 1024
PROBE_PATH = "rift_corpus_probe.rs"
PROBE_SOURCE = "pub fn corpus_probe(){}\n"
MAP_MODULES_MAX = 100_000
# The span startup opens while it reads the manifests and lockfiles, and the warning each
# unread input is reported under.
CONTEXT_SPAN = "dependency.context"
CONTEXT_DEGRADED = "dependency context degraded"
# `[search.text] max_chunk` at its default. The corpus writes no `[search.text]` table, so
# `large_files` stays `split`: a file past this many bytes is indexed as whole-line chunks
# of at most this size, and its text past the first chunk still answers search.
TEXT_CHUNK_BYTES = 1 << 20
FILE_PREFIX = "rift://source/project/"
# A run of identifier bytes, which a `pattern` matches literally with no escaping.
PATTERN_TOKEN = re.compile(rb"[A-Za-z_][A-Za-z0-9_]{7,63}")
# The characters the Rust `regex` crate's syntax reserves, each escaped with a backslash
# to match itself (`regex_syntax::is_meta_character`).
PATTERN_META = re.compile(r"[\\.+*?()|\[\]{}^$#&\-~]")
# Characters one `pattern` may hold (`SEARCH_PATTERN_CHARS_MAX`).
PATTERN_CHARS_MAX = 1_024
# The record each build writes for a file it holds as text its syntax provider does not
# parse; a file it leaves out gets `file left out of the index` instead.
HELD_UNPARSED_RECORD = "file held unparsed in the index"
# The record the history task writes as each store batch starts, with `pending`, the
# commits its fill plan has not analyzed yet. A span reaches server output only when it
# closes, so this record is what shows a batch in flight.
HISTORY_BATCH_STARTED = "history batch started"
HISTORY_BATCH = "history.batch"
# The record each index capture writes as it starts, under the `index.build` operation.
INDEX_CAPTURE_STARTED = "index capture started"
INDEX_BUILD = "index.build"
INDEX_PUBLISH = "index.publish"
# The record each index publication writes, under the `index.publish` operation.
INDEX_PUBLISHED = "index snapshot published"


def map_paths(answer: JsonObject) -> set[str]:
    """Read exact paths from the map's named fields and escaped symbol FQDNs."""
    string_value(answer.get("revision"), "map revision")
    found = {
        string_value(value, "map documentation path")
        for value in array_value(answer.get("docs", []), "map documentation")
    }
    pending = [
        object_value(value, "map module")
        for value in array_value(answer.get("modules", []), "map modules")
    ]
    visited = 0
    while pending:
        module = pending.pop()
        visited += 1
        require(visited <= MAP_MODULES_MAX, "map module count exceeded 100000")
        found.add(string_value(module.get("path"), "map module path"))
        children = array_value(module.get("children", []), "map module children")
        require(
            visited + len(pending) + len(children) <= MAP_MODULES_MAX,
            "map module count exceeded 100000",
        )
        pending.extend(object_value(child, "map module") for child in children)
    symbols = list(array_value(answer.get("entry_points", []), "map entry points"))
    symbols.extend(
        object_value(value, "map hub").get("symbol")
        for value in array_value(answer.get("hubs", []), "map hubs")
    )
    for value in symbols:
        identity = string_value(value, "map symbol FQDN")
        prefix = "rift://symbol/"
        require(identity.startswith(prefix), f"invalid map symbol FQDN: {identity}")
        language, separator, tail = identity.removeprefix(prefix).partition("/")
        require(
            bool(language and separator), f"map symbol lost its language: {identity}"
        )
        encoded, separator, name = tail.rpartition("/")
        require(
            bool(encoded and separator and name),
            f"map symbol lost its path or name: {identity}",
        )
        require(
            re.search(r"%(?![0-9A-Fa-f]{2})", encoded) is None,
            f"map symbol path has an invalid percent escape: {identity}",
        )
        found.add(unquote(encoded, errors="strict"))
    return found


def symbol_pool(candidates: list[JsonObject]) -> dict[str, JsonObject]:
    """Keep established symbol FQDNs for exact reads without minting raw IDs."""
    require(len(candidates) <= SYMBOL_POOL_MAX, "symbol pool exceeded 4000 hits")
    identities: dict[str, JsonObject] = {}
    for candidate in candidates:
        language = literal(candidate, "language")
        symbol = object_value(candidate.get("symbol"), "symbol term")
        if symbol.get("type") == "blank_node":
            continue
        identity = iri(candidate, "symbol")
        if identity in identities:
            require(
                literal(identities[identity], "language") == language,
                f"one identity named two languages: {identity}",
            )
        else:
            identities[identity] = candidate
    return identities


def declaration_pool(
    candidates: list[JsonObject],
) -> dict[tuple[str, str, int, int], JsonObject]:
    """Deduplicate physical declarations while retaining unresolved source facts."""
    require(len(candidates) <= SYMBOL_POOL_MAX, "symbol pool exceeded 4000 hits")
    declarations: dict[tuple[str, str, int, int], JsonObject] = {}
    for candidate in candidates:
        language = literal(candidate, "language")
        literal(candidate, "name")
        path = literal(candidate, "path")
        start = int(literal(candidate, "start"))
        end = int(literal(candidate, "end"))
        require(start < end, "symbol range must be nonempty")
        key = (language, path, start, end)
        if key in declarations:
            previous = declarations[key]
            require(
                all(
                    previous.get(field) == candidate.get(field)
                    for field in ("name", "kind", "language")
                ),
                f"one declaration named two symbols: {key}",
            )
        else:
            declarations[key] = candidate
    return declarations


def language_counts(candidates: list[JsonObject]) -> JsonObject:
    counts: dict[str, int] = {}
    for candidate in declaration_pool(candidates).values():
        language = literal(candidate, "language")
        counts[language] = counts.get(language, 0) + 1
    return {language: count for language, count in sorted(counts.items())}


def sample_symbols(
    candidates: list[JsonObject], count: int, seed: int, required: set[str]
) -> list[JsonObject]:
    """Sample physical declarations across every emitted language without repetition."""
    require(0 < count <= SYMBOL_COUNT, "symbol sample count must be within 1..200")
    pool = declaration_pool(candidates)
    require(
        len(pool) >= count, f"symbol pool has fewer than {count} unique declarations"
    )
    groups: dict[str, list[JsonObject]] = {}
    for identity in sorted(pool):
        candidate = pool[identity]
        language = literal(candidate, "language")
        groups.setdefault(language, []).append(candidate)
    require(
        required.issubset(groups),
        f"symbol pool lost required languages: {sorted(required - groups.keys())}",
    )
    require(len(groups) <= count, "symbol count cannot represent every pooled language")
    generator = random.Random(seed)
    for language in sorted(groups):
        generator.shuffle(groups[language])
    selected: list[JsonObject] = []
    for _ in range(count):
        for language in sorted(groups):
            if groups[language]:
                selected.append(groups[language].pop())
            if len(selected) == count:
                return selected
    raise AssertionError("symbol pool exhausted before the requested count")


def records(text: str) -> list[Line]:
    """Read CLI log records without reaching the server or its index."""
    return list(lines(text))


def number(value: object, context: str) -> int:
    """Require an integer before comparing counts or using byte offsets."""
    if type(value) is not int or value < 0:
        raise AssertionError(
            f"{context}: expected a nonnegative integer, received {value!r}"
        )
    return value


def unit_path(element: JsonObject) -> str | None:
    """The project path a element's file `unit` names, its percent escapes decoded."""
    unit = element.get("unit")
    if not isinstance(unit, str) or not unit.startswith(FILE_PREFIX):
        return None
    return unquote(unit.removeprefix(FILE_PREFIX), errors="strict")


def facet_syntax(answer: JsonObject) -> list[JsonObject]:
    """Read each declaration's syntax and verify its facet address."""
    elements: list[JsonObject] = []
    for value in array_value(answer.get("declarations"), "facets declarations"):
        declaration = object_value(value, "declaration")
        facet = object_value(declaration.get("span"), "facet span")
        unit = string_value(facet.get("unit"), "facet unit")
        span = object_value(facet.get("range"), "facet range")
        start = number(span.get("start"), "facet start")
        end = number(span.get("end"), "facet end")
        require(start <= end, "facet bounds are reversed")
        expected = {"unit": unit, "range": {"start": start, "end": end}}
        for value in array_value(declaration.get("syntax"), "syntax"):
            element = object_value(value, "syntax element")
            require(
                element.get("facet") == expected and element.get("unit") == unit,
                f"syntax element names another facet at {expected}",
            )
            elements.append(element)
    return elements


def warnings(answer: JsonObject) -> list[JsonObject]:
    values = array_value(answer.get("warnings", []), "warnings")
    found = [object_value(value, "warning") for value in values]
    source = [
        warning for warning in found if warning.get("code") == "source_unavailable"
    ]
    named = [warning for warning in source if warning.get("unit") is not None]
    summaries = [warning for warning in source if warning.get("unit") is None]
    require(
        len(named) <= SOURCE_WARNINGS_MAX and len(summaries) <= 1,
        f"source warnings exceeded {SOURCE_WARNINGS_MAX} named and one summary: {source}",
    )
    require(
        not summaries
        or (len(named) == SOURCE_WARNINGS_MAX and source[-1] == summaries[0]),
        f"source warning summary must follow {SOURCE_WARNINGS_MAX} named entries: {source}",
    )
    return found


def token_past_chunk(data: bytes) -> tuple[str, int]:
    """The first token that occurs nowhere in the file's first chunk, and its first offset.

    A `pattern` search for it can only match text the index holds past that chunk, so its
    first hit lands exactly at the returned offset. Each candidate costs one scan of the
    first chunk, so the file's token count bounds the work.
    """
    require(
        len(data) > TEXT_CHUNK_BYTES,
        f"the file holds {len(data)} bytes, within one {TEXT_CHUNK_BYTES}-byte chunk",
    )
    for found in PATTERN_TOKEN.finditer(data, TEXT_CHUNK_BYTES):
        token = found.group()
        # An occurrence starting inside the first chunk may run past its end.
        if data.find(token, 0, TEXT_CHUNK_BYTES - 1 + len(token)) == -1:
            return token.decode("ascii"), data.find(token, TEXT_CHUNK_BYTES)
    raise AssertionError(f"no token first occurs past byte {TEXT_CHUNK_BYTES}")


def last_line_pattern(data: bytes) -> tuple[str, int]:
    """A `pattern` matching the file's last nonblank line literally, and its first offset.

    Each character the `regex` syntax reserves is escaped, so the pattern's first hit
    lands at the first occurrence of that line's text.
    """
    lines = [line for line in data.splitlines() if line.strip()]
    require(bool(lines), "the file holds no nonblank line")
    line = lines[-1].decode("utf-8")
    pattern = PATTERN_META.sub(lambda found: "\\" + found.group(), line)
    require(
        len(pattern) <= PATTERN_CHARS_MAX,
        f"the last line escapes to {len(pattern)} characters, past {PATTERN_CHARS_MAX}",
    )
    return pattern, data.find(lines[-1])


def named_paths(warning: JsonObject) -> set[str]:
    """The project paths one warning names through its `unit` or `files`."""
    identities: list[Json] = [warning["unit"]] if "unit" in warning else []
    identities.extend(array_value(warning.get("files", []), "warning files"))
    found: set[str] = set()
    for value in identities:
        identity = string_value(value, "warning file")
        require(identity.startswith(FILE_PREFIX), f"invalid file identity: {identity}")
        found.add(unquote(identity.removeprefix(FILE_PREFIX), errors="strict"))
    return found


def chunked_answer(answer: JsonObject, path: str, size: int, offset: int) -> None:
    """Require a pattern hit at the expected offset in the complete file."""
    hits = bindings(answer)
    require(bool(hits), f"{path}: no pattern hit at byte {offset}: {answer}")
    first = object_value(hits[0], "pattern hit")
    observed = (
        literal(first, "path"),
        literal(first, "target"),
        int(literal(first, "size")),
    )
    require(
        observed == (path, "file", size),
        f"expected a file hit on {path} holding {size} bytes, received {observed}",
    )
    start = int(literal(first, "start"))
    require(start == offset, f"{path}: first hit at byte {start}, expected {offset}")


def chunked_warnings(observed: list[JsonObject], path: str) -> list[str]:
    """Return warning codes naming the file and reject a skipped large file."""
    named = []
    for warning in observed:
        code = string_value(warning.get("code"), "warning code")
        require(code != "large_file_skipped", f"split skipped a large file: {warning}")
        if path in named_paths(warning):
            named.append(code)
    return named


def logged_read_warnings(rows: list[Line]) -> list[JsonObject]:
    """Decode bounded diagnostic records after the server strips them from replies."""
    observed = []
    for row in rows:
        if row.operation != "read.warning":
            continue
        payload = json.loads(row.label("evidence"))
        if isinstance(payload, str):
            payload = json.loads(payload)
        warning = object_value(payload, "logged read warning")
        require(
            warning.get("code") == row.label("warning_code"),
            "logged warning code disagrees with its evidence",
        )
        observed.append(warning)
    return observed


def build_records(found: list[Line], path: str) -> list[str]:
    """The messages of the index-build records naming `path`, in page order."""
    return [
        HELD_UNPARSED_RECORD if row.is_message(HELD_UNPARSED_RECORD) else row.rest
        for row in found
        if row.operation == "index.build" and row.label("path") == path
    ]


def lexical_breach(records: list[Line], maximum: int) -> int:
    """Require the failed lexical commit to log the exact bound and observed count."""
    found = [
        record.label("error")
        for record in records
        if record.operation == "search.commit" and record.label("outcome") == "error"
    ]
    require(len(found) == 1, "lexical overflow must log exactly one failed commit")
    detail = found[0]
    matched = re.search(
        rf"lexical index received more units than its accepted limit of {maximum}: "
        r"field units_max, observed ([0-9]+); "
        # The workspace lane wraps the refusal in its retry; the repository lane reports it.
        rf"(?:resend the same request after a short delay|reduce indexed units below {maximum} and retry)",
        detail,
    )
    if matched is None:
        raise AssertionError(f"lexical commit record lost its exact bound: {detail}")
    observed = int(matched.group(1))
    require(observed > maximum, f"lexical observed {observed} did not exceed {maximum}")
    return observed


def no_failed_builds(found: list[Line]) -> None:
    failures = [record for record in found if record.is_message("index rebuild failed")]
    require(not failures, f"index build failed: {failures}")


def exact_degradation(found: list[Line], expected: str | None) -> None:
    reasons = [
        (
            string_value(
                record.fields(CONTEXT_DEGRADED).get("resolver"), "dependency resolver"
            ),
            string_value(
                record.fields(CONTEXT_DEGRADED).get("reason"), "dependency reason"
            ),
        )
        for record in found
        if record.is_message(CONTEXT_DEGRADED)
    ]
    drops = sorted(
        (resolver, reason)
        for resolver, reason in reasons
        if "package.json manifests were not read" in reason
    )
    required = [] if expected is None else [("bun", expected), ("npm", expected)]
    require(
        drops == required,
        f"manifest degradation: expected {required!r}, observed {drops!r}",
    )


def active_stdout(output: str, operation: str, epoch: str | None) -> str:
    """Require synchronous start without a later matching close record.

    A close under `✗` ends the operation as a close under `✓` does: a build that failed
    before the stop is not in flight at the stop.
    """
    require(
        output.endswith("\n"), f"{operation}: stderr ends with an incomplete record"
    )
    if operation == "history":
        batch = open_history_batch(output)
        if batch is None:
            raise AssertionError(
                "history: no store batch with pending commits is open on stderr"
            )
        return batch
    rows = output.splitlines()
    started = [
        index
        for index, row in enumerate(rows)
        if starts_phase(parse_line(row), "index", INDEX_BUILD, INDEX_CAPTURE_STARTED)
    ]
    require(bool(started), f"{operation}: synchronous start record is absent")
    start = started[-1]
    captured = re.search(r"\bepoch=(\d+)(?: |$)", rows[start])
    if captured is None:
        raise AssertionError("rebuild start has no epoch")
    observed_epoch = captured.group(1)
    require(
        observed_epoch != "0" and (epoch is None or observed_epoch == epoch),
        "rebuild start must name the current epoch after startup",
    )
    epoch_pattern = rf"\bepoch={re.escape(observed_epoch)}(?: |$)"
    for row in rows[start + 1 :]:
        record = parse_line(row)
        if record is None:
            continue
        closed = closes_span(record, INDEX_BUILD)
        completed = (
            closed and re.search(epoch_pattern, record.text) is not None
        ) or record.operation == INDEX_PUBLISH
        require(not completed, f"{operation} completed before stop on stderr: {row}")
    return rows[start]


def starts_phase(
    record: Line | None, component: str, operation: str, message: str
) -> bool:
    """Whether `record` is the `phase=start` record `message` of `component`'s
    `operation`."""
    return (
        record is not None
        and record.component == component
        and record.operation == operation
        and record.is_message(message)
        and record.fields(message).get("phase") == "start"
    )


def startup_published(output: str) -> bool:
    """Whether `output` holds the index publication the startup triggered."""
    return any(
        record.operation == INDEX_PUBLISH
        and record.is_message(INDEX_PUBLISHED)
        and record.fields(INDEX_PUBLISHED).get("trigger") == "startup"
        for record in map(parse_line, output.splitlines())
        if record is not None
    )


def open_history_batch(output: str) -> str | None:
    """The newest history store batch start with pending commits and no close record.

    The history task runs one batch at a time, so a close record after the newest
    start closes that batch. A batch that starts with no pending commit analyzes none.
    """
    rows = output.splitlines()
    started = [
        index
        for index, row in enumerate(rows)
        if starts_phase(
            parse_line(row), "history", HISTORY_BATCH, HISTORY_BATCH_STARTED
        )
    ]
    if not started:
        return None
    start = started[-1]
    pending = re.search(r"\bpending=(\d+)(?: |$)", rows[start])
    if pending is None or int(pending.group(1)) == 0:
        return None
    for row in rows[start + 1 :]:
        record = parse_line(row)
        if record is not None and closes_span(record, HISTORY_BATCH):
            return None
    return rows[start]


@dataclasses.dataclass(frozen=True)
class LexicalContent:
    """Exact stored rows, excluding the probe path."""

    units: int
    bytes: int
    digest: str


REPOSITORY_LIVE = """WITH RECURSIVE ancestors(id, depth) AS (
    VALUES(?1, 0) UNION ALL SELECT g.parent, a.depth + 1 FROM ancestors a
    JOIN repo_generations g ON g.id = a.id WHERE g.parent IS NOT NULL
), ranked AS (
    SELECT p.path, p.lexical,
        row_number() OVER (PARTITION BY p.path ORDER BY a.depth) AS ordinal
    FROM ancestors a JOIN repo_paths p ON p.generation = a.id
), live AS MATERIALIZED (
    SELECT path, lexical FROM ranked WHERE ordinal = 1 AND lexical IS NOT NULL
)"""
"""The paths a repository generation serves, each with the projection its nearest
generation published. The query mirrors `rift-index/src/repository_lexical/search.rs`."""


def git_directories(root: Path) -> tuple[Path, Path] | None:
    """The administrative and common Git directories of the checkout at `root`."""
    git = root / ".git"
    if git.is_file():
        line = git.read_text(encoding="utf-8").strip()
        require(line.startswith("gitdir: "), f"invalid worktree pointer: {git}")
        git = (root / line.removeprefix("gitdir: ")).resolve(strict=True)
    elif not git.is_dir():
        return None
    pointer = git / "commondir"
    common = (
        (git / pointer.read_text(encoding="utf-8").strip()).resolve(strict=True)
        if pointer.exists()
        else git
    )
    return git, common


def index_database(root: Path) -> Path:
    """The index database a server for `root` writes.

    Git worktrees share the repository index in the common Git directory; an
    unversioned workspace keeps its own below `.rift`.
    """
    directories = git_directories(root)
    if directories is None:
        return root / ".rift" / "index"
    return directories[1] / ".rift" / "index"


def checkout_generation(connection: sqlite3.Connection, root: Path) -> int:
    """The generation the checkout at `root` serves from the repository index."""
    directories = git_directories(root)
    if directories is None:
        raise AssertionError(f"{root} is not a Git checkout")
    registration = (directories[0] / "rift-worktree-id").read_bytes()
    heads = connection.execute(
        "SELECT generation FROM repo_views WHERE registration = ?", (registration,)
    ).fetchall()
    require(len(heads) == 1, f"expected one published checkout head, found {heads}")
    return int(heads[0][0])


def _read_only(database: Path) -> sqlite3.Connection:
    return sqlite3.connect(f"{database.as_uri()}?mode=ro", uri=True, timeout=5.0)


def lexical_content(root: Path) -> LexicalContent:
    """Hash the ordered lexical rows of every path other than the probe.

    An unversioned workspace keeps `lexical_documents` in `.rift/index`, owned by
    rift-index/src/lexical.rs; every ranking column is hashed. A Git checkout serves
    projections from the repository index, owned by rift-index/src/repository_lexical.rs;
    an unrelated path keeps its projection row id, document identities, ranges and token
    counts. Diagnostics and the revision row change on each publication; unrelated
    document rows must not.
    """
    digest = hashlib.sha256()
    count = size = 0
    database = index_database(root)
    with closing(_read_only(database)) as connection:
        if git_directories(root) is None:
            cursor = connection.execute(
                "SELECT identity,path,kind,digest,byte_length,byte_offset,name,qualified_name,"
                "identifier_terms,signature,documentation,file_content "
                "FROM lexical_documents WHERE path != ? ORDER BY identity",
                (PROBE_PATH,),
            )
        else:
            connection.execute("BEGIN")
            generation = checkout_generation(connection, root)
            cursor = connection.execute(
                f"{REPOSITORY_LIVE} SELECT live.path,live.lexical,d.identity,d.kind,"
                "d.byte_offset,d.byte_length,d.tokens FROM live "
                "JOIN repo_lexical_documents d ON d.projection = live.lexical "
                "WHERE live.path != ?2 ORDER BY live.path,d.identity",
                (generation, PROBE_PATH),
            )
        for row in cursor:
            count += 1
            encoded = json.dumps(
                row, ensure_ascii=False, separators=(",", ":")
            ).encode()
            size += len(encoded)
            require(
                count <= LEXICAL_UNITS_MAX,
                "lexical row count exceeded configured maximum",
            )
            require(
                size <= LEXICAL_BYTES_MAX * 4,
                "lexical row bytes exceeded bounded content and identities",
            )
            digest.update(len(encoded).to_bytes(8, "big"))
            digest.update(encoded)
    require(count > 0, "lexical content is empty; the index did not publish")
    return LexicalContent(count, size, digest.hexdigest())


DATABASE_FILES = tuple(
    f"{database}{suffix}"
    for database in ("index", "metrics", "vectors")
    for suffix in ("", "-wal", "-shm")
)
"""Each workspace database and the sidecar files SQLite keeps beside it."""


def database_path(root: Path, name: str) -> Path:
    """Where `name`, a `DATABASE_FILES` entry, lives for the workspace at `root`."""
    if name.startswith("index"):
        return index_database(root).with_name(name)
    return root / ".rift" / name


def database_bytes(root: Path) -> JsonObject:
    """Size each workspace database and its sidecar files; an absent file is left out."""
    return {
        name: path.stat().st_size
        for name in DATABASE_FILES
        if (path := database_path(root, name)).is_file()
    }


STOP_SIZE_FILES = tuple(
    f"{database}{suffix}"
    for database in ("index", "metrics", "vectors")
    for suffix in ("", "-wal")
)
"""The files whose size a stop records; `vectors` exists after the first vector operation."""

ABSENT = "absent"


def stop_sizes(root: Path) -> JsonObject:
    """Size each `STOP_SIZE_FILES` entry; a missing file reads `"absent"`."""
    return {
        name: path.stat().st_size if path.is_file() else ABSENT
        for name in STOP_SIZE_FILES
        for path in (database_path(root, name),)
    }


def probe_units(root: Path) -> int:
    """Count only the probe's persisted units after the lexical lane commits."""
    with closing(_read_only(index_database(root))) as connection:
        if git_directories(root) is None:
            row = connection.execute(
                "SELECT COUNT(*) FROM lexical_documents WHERE path = ?", (PROBE_PATH,)
            ).fetchone()
        else:
            connection.execute("BEGIN")
            try:
                generation = checkout_generation(connection, root)
            except AssertionError:
                return 0
            row = connection.execute(
                f"{REPOSITORY_LIVE} SELECT COUNT(*) FROM live "
                "JOIN repo_lexical_documents d ON d.projection = live.lexical "
                "WHERE live.path = ?2",
                (generation, PROBE_PATH),
            ).fetchone()
    require(row is not None, "lexical probe count returned no row")
    return number(row[0], "lexical probe units")


def churn_answer(
    tool: str,
    answer: JsonObject,
    sources: list[str],
    identity: str | None,
    probe_path: str = PROBE_PATH,
) -> tuple[str, str]:
    """Require one probe declaration with source from a complete authored revision."""
    answer = only_symbol(answer) if tool == "facets" else answer
    warnings(answer)
    if tool == "facets":
        elements = facet_syntax(answer)
        matches = [element for element in elements if element.get("index") == 0]
        require(
            answer.get("fqdn") is not None and len(matches) == 1,
            "elements lost probe declaration",
        )
        hit = matches[0]
        require(
            hit.get("unit") == f"{FILE_PREFIX}{probe_path}",
            f"{tool} returned another probe path",
        )
        excerpt = hit.get("source")
        found = string_value(answer.get("fqdn"), "probe identity")
    else:
        rows = bindings(answer)
        require(len(rows) == 1, f"{tool} lost probe declaration")
        hit = object_value(rows[0], "probe hit")
        found = iri(hit, "symbol")
        if identity is None:
            require(
                literal(hit, "path") == probe_path, "search returned another probe path"
            )
        else:
            require(
                iri(hit, "unit") == project_source_unit(probe_path),
                "search returned another probe unit",
            )
        excerpt = literal(hit, "source")
    require(identity is None or found == identity, f"{tool} changed probe identity")
    source = string_value(excerpt, "probe source")
    require(
        source in sources,
        f"{tool} returned source outside the expected revisions: {source}",
    )
    if tool == "search":
        start, end = int(literal(hit, "start")), int(literal(hit, "end"))
    else:
        span = object_value(hit.get("range"), "probe range")
        start, end = (
            number(span.get("start"), "probe start"),
            number(span.get("end"), "probe end"),
        )
    require(
        start == 0 and end == len(source.encode()),
        f"{tool} probe range disagrees with source",
    )
    return found, source
