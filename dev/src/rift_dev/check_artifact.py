"""Prove a supplied binary serves reads and stops."""

from __future__ import annotations

from pathlib import Path

from dulwich.repo import Repo

from rift_dev.local_index_read import settled_local
from rift_dev.nextest_run import retained_collector
from rift_dev.query import (
    bindings,
    declaration_request,
    incoming_references_request,
    iri,
    literal,
    project_source_unit,
)
from rift_dev.rift_test_client import (
    POLL_SECONDS,
    Client,
    JsonObject,
    Server,
    array_value,
    collector_line,
    gate_deadline,
    object_value,
    only_symbol,
    require,
    retain_collector,
    retained_directory,
    verify_version,
)
from rift_dev.trace import TEST_CASE_KEY, Collector, resource_attribute

ARTIFACT_SECONDS = 240.0
CONFIGURATION = "[search.vector]\ndisabled = true\n"
SOURCE = "pub fn beacon_one() -> u8 { 1 }\npub fn beacon_two() -> u8 { beacon_one() }\n"


def lay_out_workspace(root: Path) -> None:
    """Use source-only files so language package resolution reaches no network."""
    with Repo.init(root):
        pass
    (root / "rift.toml").write_text(CONFIGURATION, encoding="utf-8", newline="")
    (root / "lib.rs").write_text(SOURCE, encoding="utf-8", newline="")
    (root / "Cargo.toml").write_text(
        "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        encoding="utf-8",
        newline="",
    )
    (root / "README.md").write_text("# Beacon\n", encoding="utf-8", newline="")


async def symbol_hit(client: Client, name: str, language: str = "rust") -> JsonObject:
    """Select an exact named declaration from the validated lookup answer."""
    answer = await settled_local(
        client,
        "search",
        declaration_request(name),
        seconds=ARTIFACT_SECONDS,
        poll_seconds=POLL_SECONDS,
        selection="current",
    )
    matches = [
        row
        for row in bindings(answer)
        if literal(row, "name") == name and literal(row, "language") == language
    ]
    require(len(matches) == 1, f"expected one {name} declaration: {answer}")
    return matches[0]


def symbol_fqdn(hit: JsonObject) -> str:
    """Use the read side's emitted identity as the traversal seed."""
    return iri(hit, "symbol")


async def symbol_read(client: Client, hit: JsonObject) -> JsonObject:
    """Read the observed identity and retain its original declaration location."""
    identity = symbol_fqdn(hit)
    answer = only_symbol(await client.call("symbols", {"fqdn": identity}))
    require(
        object_value(answer.get("symbol"), "symbol").get("fqdn") == identity,
        f"symbol FQDN changed: {answer}",
    )
    declarations = array_value(answer.get("declarations"), "symbol declarations")
    require(len(declarations) == 1, f"expected one declaration: {answer}")
    declaration = object_value(declarations[0], "declaration")
    path = declaration.get("path")
    require(isinstance(path, str), f"local declaration has no path: {answer}")
    require(
        isinstance(path, str) and project_source_unit(path) == iri(hit, "unit"),
        f"symbol declaration changed unit: {answer}",
    )
    require(
        declaration.get("range")
        == {"start": int(literal(hit, "start")), "end": int(literal(hit, "end"))},
        f"symbol declaration changed range: {answer}",
    )
    source = object_value(declaration.get("source"), "declaration source")
    require(
        source.get("span")
        == {"unit": iri(hit, "unit"), "range": declaration.get("range")}
        and source.get("text") == literal(hit, "source"),
        f"symbol source disagrees with the selected declaration: {answer}",
    )
    return declaration


async def incoming_references(client: Client, seed: str) -> JsonObject:
    """Read incoming reference edges through the served query surface."""
    return await client.call("search", incoming_references_request(seed))


async def check_reads(client: Client) -> None:
    """Read known content and require MCP to return its source."""
    search = await settled_local(
        client,
        "search",
        declaration_request("beacon_one"),
        seconds=ARTIFACT_SECONDS,
        poll_seconds=POLL_SECONDS,
        selection="current",
    )
    require(
        bool(bindings(search)),
        f"search missed beacon_one: {search}",
    )
    before = await symbol_hit(client, "beacon_one")
    await symbol_read(client, before)
    require(
        literal(before, "source") == "pub fn beacon_one() -> u8 { 1 }",
        f"unexpected source: {before}",
    )


async def check_external_change(client: Client, root: Path) -> None:
    """Require the next source read to observe an external filesystem write."""
    expected = SOURCE.replace("{ 1 }", "{ 3 }")
    path = root / "lib.rs"
    path.write_bytes(expected.encode("utf-8"))
    after = await symbol_hit(client, "beacon_one")
    await symbol_read(client, after)
    require(
        literal(after, "source") == "pub fn beacon_one() -> u8 { 3 }",
        f"filesystem change was absent from reads: {after}",
    )
    require(
        path.read_bytes() == expected.encode("utf-8"),
        "source read changed filesystem bytes",
    )


def check_database_readings_follow_close(telemetry: Collector) -> None:
    """Require standard OTLP to retain database readings after the server closes SQLite."""
    telemetry.settle()
    closes = [
        entry
        for entry in telemetry.logs.between(None, None)
        if entry.body == "database closed; the write-ahead log stays for the next open"
        and ("operation", "database.close") in entry.attributes
    ]
    require(bool(closes), "the collector retains the database.close record")
    close_time = max(entry.time_unix_nano for entry in closes)
    instances = {entry.instance for entry in closes}
    points = telemetry.metrics.between(None, None)
    for namespace in ("index", "metrics"):
        for name, attribute, value in (
            ("sqlite.file.size", "sqlite.file.type", "database"),
            ("sqlite.file.size", "sqlite.file.type", "wal"),
            ("sqlite.page.count", "sqlite.page.state", "used"),
            ("sqlite.page.count", "sqlite.page.state", "free"),
        ):
            require(
                any(
                    point.name == name
                    and ("db.namespace", namespace) in point.attributes
                    and (attribute, value) in point.attributes
                    and point.instance in instances
                    and point.time_unix_nano > close_time
                    for point in points
                ),
                f"the collector retains post-close {name} for {namespace} with {attribute}={value}",
            )


async def check_artifact(binary: Path, version: str) -> None:
    """Run the real executable without compiling or replacing its bytes."""
    async with gate_deadline("artifact", ARTIFACT_SECONDS):
        verify_version(binary, version)
        base = retained_directory("artifact")
        root = base / "workspace"
        root.mkdir()
        lay_out_workspace(root)
        with (
            retained_collector(base) as telemetry,
            Server(
                binary,
                root,
                base / "server.log",
                # The server's export is filed under the runner as its `test.case.name`.
                env={
                    "OTEL_RESOURCE_ATTRIBUTES": resource_attribute(
                        TEST_CASE_KEY, "artifact"
                    )
                },
                collector=telemetry,
            ) as server,
        ):
            try:
                async with server.connect() as client:
                    await check_reads(client)
                    await check_external_change(client, root)
                server.stop()
                check_database_readings_follow_close(telemetry)
            except BaseException as error:
                for note in server.evidence():
                    error.add_note(note)
                error.add_note(collector_line(telemetry))
                raise
            finally:
                retain_collector(base, telemetry)
            print(collector_line(telemetry), flush=True)
