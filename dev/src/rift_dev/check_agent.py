"""Drive read tools and resources through a validating MCP client."""

from __future__ import annotations

import asyncio
from pathlib import Path

from dulwich.repo import Repo

from rift_dev.check_artifact import (
    CONFIGURATION,
    check_external_change,
    check_reads,
    incoming_references,
    lay_out_workspace,
    symbol_fqdn,
    symbol_hit,
)
from rift_dev.corpus_assertions import check_map_pages
from rift_dev.log_records import parse_line
from rift_dev.nextest_run import retained_collector
from rift_dev.query import (
    bindings,
    iri,
    literal,
    project_source_unit,
    usage_request,
)
from rift_dev.rift_test_client import (
    Client,
    Server,
    array_value,
    collector_line,
    gate_deadline,
    object_value,
    require,
    retain_collector,
    retained_directory,
    source_range,
    string_value,
    symbol_address,
    symbol_sources,
    verify_version,
)
from rift_dev.trace import TEST_CASE_KEY, Collector, resource_attribute

AGENT_SECONDS = 300.0
READ_TOOLS = {"search", "symbols"}
RESOURCE_URIS = {"rift://map"}


PYTHON_SOURCE = "def serve(port: int) -> int:\n    return port\n\n\ndef caller() -> int:\n    return serve(8080)\n"
PYTHON_METADATA = """[build-system]
requires=['setuptools==80.9.0']
build-backend='setuptools.build_meta'
[tool.setuptools]
py-modules=['service']
"""
STANDARD_INT = "rift://symbol/python/builtins#int"
# Resolve runtime declarations from the embedded engine's stubs in this fixture.
PYTHON_CONFIGURATION = """
[global]
enabled = false

[languages.python.lsp]
embedded = "ty"
retry = { attempts = 12, delay = "250ms", delay_limit = "2s" }

[languages.python.lsp.timeouts]
start = "2m"
request = "2m"
"""


async def check_embedded_references(client: Client, root: Path) -> None:
    """Compare language-engine references and usage locations with authored bytes."""
    seed = symbol_fqdn(await symbol_hit(client, "serve", "python"))
    answer = await incoming_references(client, seed)
    callers = bindings(answer)
    require(
        [iri(row, "caller") for row in callers]
        == ["rift://symbol/python/service#caller"],
        f"callers: {answer}",
    )
    answer = await client.call("search", usage_request(seed))
    original = (root / "service.py").read_bytes()
    call = original.rindex(b"serve")
    ranges = [
        (iri(row, "unit"), int(literal(row, "start")), int(literal(row, "end")))
        for row in bindings(answer)
    ]
    require(
        ranges
        == [
            (
                "rift://source?namespace=local&path=service.py",
                call,
                call + len(b"serve"),
            )
        ],
        f"usage differs from authored range: {answer}",
    )
    require(original == PYTHON_SOURCE.encode(), "reference read changed source bytes")


async def check_mixed_references(client: Client) -> None:
    """Require a complete mixed edge answer to carry the edges of every language.

    The Python annotations also name the standard-library `int` the static pass and the
    engine both establish.
    """
    expected = {
        (
            symbol_fqdn(await symbol_hit(client, caller, language)),
            symbol_fqdn(await symbol_hit(client, target, language)),
        )
        for caller, target, language in (
            ("caller", "serve", "python"),
            ("beacon_two", "beacon_one", "rust"),
        )
    } | {
        (symbol_fqdn(await symbol_hit(client, caller, "python")), STANDARD_INT)
        for caller in ("caller", "serve")
    }
    answer = await client.call(
        "search", {"query": "SELECT ?caller ?target { ?caller :references ?target }"}
    )
    require("warnings" not in answer, f"mixed edge answer is partial: {answer}")
    observed = {(iri(row, "caller"), iri(row, "target")) for row in bindings(answer)}
    require(
        observed == expected,
        f"complete mixed edge answer differs from the Python and Rust edges: {answer}",
    )


async def check_python_references(
    binary: Path, base: Path, telemetry: Collector
) -> None:
    """Read edge metadata from a complete served Python workspace."""
    root = base / "python"
    root.mkdir()
    with Repo.init(root):
        pass
    (root / "rift.toml").write_text(
        CONFIGURATION
        + "[source]\ninclude=['service.py','pyproject.toml']\n"
        + PYTHON_CONFIGURATION,
        encoding="utf-8",
        newline="",
    )
    (root / "service.py").write_text(PYTHON_SOURCE, encoding="utf-8", newline="")
    (root / "pyproject.toml").write_text(PYTHON_METADATA, encoding="utf-8", newline="")
    with Server(
        binary,
        root,
        base / "python-server.log",
        env={"OTEL_RESOURCE_ATTRIBUTES": resource_attribute(TEST_CASE_KEY, "agent")},
        collector=telemetry,
    ) as server:
        try:
            async with server.connect() as client:
                await check_embedded_references(client, root)
        except BaseException as error:
            for note in server.evidence():
                error.add_note(note)
            raise


async def check_resources(client: Client) -> None:
    """Read every advertised resource and assert its useful payload."""
    async with asyncio.timeout(client.call_seconds):
        listed = await client.session.list_resources()
    require(
        listed.next_cursor is None, "resource listing requires a new pagination case"
    )
    observed = {str(resource.uri) for resource in listed.resources}
    require(observed == RESOURCE_URIS, f"resource coverage differs: {observed}")
    orientation = await client.resource("rift://map")
    languages = array_value(orientation.get("languages"), "map.languages")
    rust = next(
        (
            language
            for language in languages
            if isinstance(language, dict) and language.get("language") == "rust"
        ),
        {},
    )
    require(
        rust.get("enabled") is True and rust.get("syntax") is True,
        "map lost the fixture's Rust settings",
    )
    require(
        bool(array_value(rust.get("include"), "map Rust include")),
        "map lost Rust include patterns",
    )
    files = rust.get("files")
    require(
        type(files) is int and files > 0, "map did not count the fixture's Rust files"
    )
    string_value(orientation.get("revision"), "map.revision")


async def check_complete_map(client: Client, root: Path) -> None:
    """Walk enough pages to check the ordering of ties across page boundaries."""
    names = [f"map_item_{index:03}" for index in range(203)]
    with (root / "lib.rs").open("a", encoding="utf-8", newline="") as source:
        for name in names:
            source.write(f"pub fn {name}() {{}}\n")
    await symbol_hit(client, names[-1])
    symbols = await check_map_pages(
        client, await client.resource("rift://map"), complete=True
    )
    expected = {f"rift://symbol/rust/beacon#{name}" for name in names}
    require(
        expected <= symbols, f"map missed declarations: {sorted(expected - symbols)}"
    )


async def declaration_contribution(client: Client, name: str) -> str:
    """Prove symbol and syntax reads answer the searched declaration in one context."""
    hit = await symbol_hit(client, name)
    identity = symbol_fqdn(hit)
    address = symbol_address(identity)
    answer = await client.call("symbols", {"symbol": address})
    sources = symbol_sources(answer, address)
    require(len(sources) == 1, f"expected one source: {answer}")
    source = sources[0]
    path, start, end = source_range(source)
    require(project_source_unit(path) == iri(hit, "unit"), f"changed unit: {answer}")
    require(
        start == int(literal(hit, "start")) and end == int(literal(hit, "end")),
        f"changed range: {answer}",
    )
    contribution_span = {
        "unit": iri(hit, "unit"),
        "range": {"start": start, "end": end},
    }
    require(
        await client.source(string_value(source.get("source"), "source address"))
        == literal(hit, "source").encode(),
        f"symbol source disagrees with selected declaration: {answer}",
    )
    context = object_value(answer.get("context"), "symbol context")
    listing = await client.call(
        "search",
        {
            "query": f"SELECT (<{identity}> AS ?symbol) ?index ?unit ?start ?end ?source {{ "
            f"?element a :SyntaxElement; :of <{identity}>; :index ?index; :source ?source; "
            ":range [ :unit ?unit; :start ?start; :end ?end ] } ORDER BY ?index",
        },
    )
    require(
        listing.get("context") == context,
        f"syntax answered another context: {listing}",
    )
    elements = bindings(listing)
    require(bool(elements), f"source listed no syntax: {listing}")
    element = object_value(elements[0], "item element")
    require(
        iri(element, "symbol") == identity, f"syntax changed the symbol FQDN: {listing}"
    )
    require(
        iri(element, "unit") == contribution_span["unit"],
        f"syntax changed declaration unit: {listing}",
    )
    require(
        int(literal(element, "start")) == start
        and int(literal(element, "end")) == end
        and int(literal(element, "index")) == 0,
        f"expected item element at index 0 of the selected source: {listing}",
    )
    require(
        literal(element, "source") == literal(hit, "source"),
        f"syntax changed source: {listing}",
    )
    return identity


async def check_agent(
    binary: Path, directory: Path, version: str | None = None
) -> None:
    """Exercise all tools through a real proxy over one disposable workspace."""
    async with gate_deadline("agent", AGENT_SECONDS):
        if version is not None:
            verify_version(binary, version)
        base = retained_directory(directory)
        root = base / "workspace"
        root.mkdir()
        lay_out_workspace(root)
        configuration = root / "rift.toml"
        configuration.write_text(
            configuration.read_text() + PYTHON_CONFIGURATION,
            encoding="utf-8",
            newline="",
        )
        (root / "service.py").write_text(PYTHON_SOURCE, encoding="utf-8", newline="")
        (root / "pyproject.toml").write_text(
            PYTHON_METADATA, encoding="utf-8", newline=""
        )
        with (
            retained_collector(base) as telemetry,
            Server(
                binary,
                root,
                base / "server.log",
                # The server's export is filed under the runner as its `test.case.name`.
                env={
                    "OTEL_RESOURCE_ATTRIBUTES": resource_attribute(
                        TEST_CASE_KEY, "agent"
                    )
                },
                collector=telemetry,
            ) as server,
        ):
            try:
                async with server.connect() as client:
                    await check_reads(client)
                    await check_resources(client)
                    await check_external_change(client, root)
                    await check_mixed_references(client)
                    await declaration_contribution(client, "beacon_one")
                    await check_complete_map(client, root)
                    client.require_complete(READ_TOOLS)
                server.stop()
                logs = await asyncio.to_thread(server.read_records)
                require(
                    any(parse_line(line) is not None for line in logs.splitlines()),
                    "startup recorded no logs",
                )
                await check_python_references(binary, base, telemetry)
            except BaseException as error:
                for note in server.evidence():
                    error.add_note(note)
                error.add_note(collector_line(telemetry))
                raise
            finally:
                retain_collector(base, telemetry)
            print(collector_line(telemetry), flush=True)
