"""Export the docs and check the generated files distributed with the checkout."""

from __future__ import annotations

import difflib
import json
import tempfile
from pathlib import Path

from rift_dev.commands import REPOSITORY, CargoCommand, Command, fail

OPENAPI = "docs/public/global-api.openapi.json"
CLIENT = REPOSITORY / "crates/rift-cloud-client/src/generated.rs"

# Longest wait for the docs export, including Cargo builds.
BUILD_SECONDS_MAX = 1800.0


def schema_export(*arguments: str) -> CargoCommand:
    """`rift-schema-export`, built and run through Cargo, with `arguments`."""
    return CargoCommand(
        "run", "--locked", "-q", "-p", "rift-schema-export", "--", *arguments
    )


def generate(check: bool) -> None:
    """Exports docs and writes or checks files shipped with the checkout."""
    CargoCommand("xtask", "docs").with_timeout(BUILD_SECONDS_MAX).run()
    if check:
        schema_export("--check", "--plugin").run()
        schema_export("--check", "--global-contract", "docs").run()
        check_client()
    else:
        schema_export("--plugin").run()
        CargoCommand("xtask", "analyzer-manifest").run()
        write_client(CLIENT)


def write_client(destination: Path) -> None:
    """Generates the global API client's Rust types into `destination`."""
    document = json.loads((REPOSITORY / OPENAPI).read_text(encoding="utf-8"))
    address = document["components"]["schemas"]["SourceAddress"]
    if address.get("type") != "string" or "oneOf" not in address:
        fail("source address must retain its shared string schema")
    # oas3-gen 0.28 emits an enum<Value> for namespace-specific string conditions,
    # then applies string-length validation to that enum. The protocol codec owns
    # admission; retain every condition in the published contract.
    address.pop("oneOf")
    with tempfile.TemporaryDirectory() as directory:
        source_contract = Path(directory) / "global-api.openapi.json"
        source_contract.write_text(json.dumps(document), encoding="utf-8")
        Command(
            "oas3-gen",
            "generate",
            "types",
            "-q",
            "--enum-mode",
            "relaxed",
            "--no-ordered-collections",
            "-i",
            source_contract,
            "-o",
            destination,
        ).run()

    # oas3-gen leaves these u64 bounds unsuffixed. validator also records each as an
    # error parameter, where Rust otherwise infers i32 and refuses the literal.
    source = destination.read_text(encoding="utf-8")
    marker = "pub enum RegistryFilter {"
    registry = source.index(marker)
    start = source.rindex("#[derive(", 0, registry)
    end = source.index("\n}", registry) + 2
    source = (
        source[:start]
        + "pub type RegistryFilter = rift_protocol::identity::RegistryFilter;"
        + source[end:]
    )
    # Pattern declarations and search share one authored hit model.
    hit = source.index("pub struct SearchHit {")
    start = source.rindex("#[derive(", 0, hit)
    prefix = "#[serde_with::skip_serializing_none]\n"
    if source[:start].endswith(prefix):
        start -= len(prefix)
    end = source.index("\n}", hit) + 2
    source = source[:start] + "pub use rift_protocol::read::SearchHit;" + source[end:]
    # The generated search operation returns the same typed refusal as local reads.
    unavailable = source.index("pub enum SearchUnavailable {")
    start = source.rindex("#[derive(", 0, unavailable)
    end = source.index("\n}", source.index("impl SearchUnavailable {", unavailable)) + 2
    source = (
        source[:start]
        + "pub use rift_protocol::search_read::SearchUnavailable;"
        + source[end:]
    )
    start = source.index(
        "/// Presence or absence cannot be established in the requested selection."
    )
    end = (
        source.index("\n}", source.index("pub struct SearchUnavailableObject {", start))
        + 2
    )
    source = source[:start] + source[end:]
    # oas3-gen 0.28 tests both JSON media types with contains("json"), so the
    # problem branch otherwise consumes a typed search refusal.
    start = source.index("impl SearchPackagesRequest {")
    end = source.index("/// Response types for searchPackages", start)
    operation = source[start:end]
    operation = operation.replace('.unwrap_or("application/json")', '.unwrap_or("")')
    for media in ("application/problem+json", "application/json"):
        operation = operation.replace(
            'content_type_str.contains("json")',
            "content_type_str.split(';').next().is_some_and(|media| "
            f'media.trim().eq_ignore_ascii_case("{media}"))',
            1,
        )
    source = source[:start] + operation + source[end:]
    # Requests reuse the authored context model and its owner validation.
    context = source.index("pub struct ReadContext {")
    start = source.rindex("#[serde_with::skip_serializing_none]", 0, context)
    end = source.index("\n}", context) + 2
    source = (
        source[:start] + "pub type ReadContext = crate::ReadContext;" + source[end:]
    )
    # oas3-gen 0.28 emits String for enum items in arrays. Keep the
    # source request's typed enum in the generated client as the contract declares.
    source_include = document["components"]["schemas"]["ReadSourceParams"][
        "properties"
    ]["include"]["anyOf"]
    array = next(branch for branch in source_include if branch.get("type") == "array")
    items = array["items"]
    if items.get("type") != "string" or not items.get("enum"):
        fail("source include must retain its shared enum items")
    field = "pub include: Option<Vec<String>>,"
    if source.count(field) != 1:
        fail("generated source include must have one enum array field")
    source = source.replace(
        field, "pub include: Option<Vec<rift_protocol::source_bytes::SourceInclude>>,"
    )

    # oas3-gen expands an enum with one variant into a string constant at the field.
    # Keep the optional framework field typed by its declared enum.
    framework = (
        '#[default(Some("angular".to_string()))]\n    pub framework: Option<String>,'
    )
    if source.count(framework) != 1:
        fail("generated warning must have one framework enum field")
    source = source.replace(framework, "pub framework: Option<SyntaxFramework>,")

    destination.write_text(
        source.replace(f"//! Source: {source_contract}", f"//! Source: {OPENAPI}")
        .replace(
            "#[validate(range(min = 0, max = 9007199254740991))]",
            "#[validate(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]",
        )
        .replace(
            "#[validate(range(min = 0, max = 2147483647))]",
            "#[validate(range(min = 0_u64, max = 2_147_483_647_u64))]",
        ),
        encoding="utf-8",
    )


def check_client() -> None:
    """Fails with a unified diff when the committed client differs from a fresh one."""
    with tempfile.TemporaryDirectory() as directory:
        fresh = Path(directory) / "generated.rs"
        write_client(fresh)
        difference = unified_diff(CLIENT, fresh)
    if difference:
        print(difference, end="")
        fail(
            f"`{CLIENT.relative_to(REPOSITORY)}` is stale; regenerate it with `just generate`"
        )


def unified_diff(committed: Path, fresh: Path) -> str:
    """The unified diff from `committed` to `fresh`, empty when they match."""
    return "".join(
        difflib.unified_diff(
            committed.read_text(encoding="utf-8").splitlines(keepends=True),
            fresh.read_text(encoding="utf-8").splitlines(keepends=True),
            fromfile=str(committed.relative_to(REPOSITORY)),
            tofile="generated",
        )
    )
