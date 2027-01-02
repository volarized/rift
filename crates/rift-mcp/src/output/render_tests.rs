use rift_protocol::documentation::DocumentationHit;
use rift_protocol::error::{
    ErrorCause, ErrorCode, ErrorData, ErrorPhase, LimitEvidence, RetryDirective,
};
use rift_protocol::map::WorkspaceMap;
use rift_protocol::read::{
    CommitAuthor, DiagnosticContext, Documentation, DocumentationFormat, EdgeKind, ExactKind,
    Extensions, Language, PackageIdentity, Pagination, ProjectPath, ReadWarning, RevisionId,
    Signature, SourceAddress, SourceKind, SourceLocationKind, Symbol, SymbolAddress, SymbolKind,
    SymbolOrigin, TextRange,
};
use rift_protocol::revision::Revision;
use rift_protocol::search::{
    CommitHit, GraphHop, MatchedField, SearchHit, SearchHitTarget, SearchResult,
};
use schemars::{JsonSchema, schema_for};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use strum::VariantArray;

use super::facts::{cut_hash, moment_of, spaced_name, wire_name, wire_names};
use super::{Render, text_of};
use crate::output::text::{INDENT_UNIT, TextError, TextWriter};

fn rendered<T: Render>(answer: &T) -> String {
    text_of(answer).expect("answer renders")
}

/// Asserts that no line of `output` ends in a space.
fn assert_no_trailing_space(output: &str) {
    for line in output.split('\n') {
        assert!(!line.ends_with(' '), "trailing space in {line:?}");
    }
}

/// Asserts that `answer` renders as exactly `expected`, one entry per line, and that no line of
/// the text ends in a space.
fn golden<T: Render>(answer: &T, expected: &[&str]) {
    let output = rendered(answer);
    assert_no_trailing_space(&output);
    assert_eq!(output, text(expected));
}

/// The authored schema example at `index` of `T`, deserialized into the typed value.
fn example<T: DeserializeOwned + JsonSchema>(index: usize) -> T {
    let schema = serde_json::to_value(schema_for!(T)).expect("schema serializes");
    let example = schema["examples"][index].clone();
    serde_json::from_value(example).expect("authored example deserializes")
}

/// Every authored schema example of `T`, deserialized into the typed value.
fn examples_of<T: DeserializeOwned + JsonSchema>() -> Vec<T> {
    let schema = serde_json::to_value(schema_for!(T)).expect("schema serializes");
    schema["examples"]
        .as_array()
        .expect("the type carries authored examples")
        .iter()
        .map(|example| serde_json::from_value(example.clone()).expect("example deserializes"))
        .collect()
}

/// Asserts that the compact text of each authored example of `T` is shorter in bytes than the
/// JSON text of the same answer.
fn assert_text_shorter_than_json<T: Render + Serialize + DeserializeOwned + JsonSchema>() {
    let answers = examples_of::<T>();
    assert!(
        !answers.is_empty(),
        "{} has no example",
        std::any::type_name::<T>()
    );
    for answer in &answers {
        let json = serde_json::to_value(answer)
            .expect("answer serializes")
            .to_string();
        let compact = rendered(answer);
        assert!(
            compact.len() < json.len(),
            "text {} bytes, JSON {} bytes: {compact}",
            compact.len(),
            json.len()
        );
    }
}

fn rust() -> Language {
    Language {
        name: "rust".to_owned(),
        dialect: None,
    }
}

fn pagination(page: u64, pages: u64) -> Pagination {
    Pagination {
        page: page.saturating_add(1),
        pages,
        max_results: 10,
        total: pages.saturating_mul(10),
    }
}

fn symbol(id: Option<&str>, name: &str) -> Symbol {
    Symbol {
        fqdn: id.map(|id| SymbolAddress::parse(id).expect("canonical symbol FQDN")),
        registry: None,
        language: rust(),
        name: name.to_owned(),
        kind: ExactKind("struct".to_owned()),
        kinds: vec![SymbolKind::Type, SymbolKind::Public],
        origin: SymbolOrigin {
            location: Some(SourceLocationKind::Project),
            package: None,
            runtime: None,
            source_kind: SourceKind::Authored,
        },
        container: None,
        modifiers: Vec::new(),
        visibility: None,
        types: Vec::new(),
        signatures: Vec::new(),
        documentation: Vec::new(),
        extensions: Extensions::default(),
        document_local: false,
    }
}

fn signature(display: &str) -> Signature {
    serde_json::from_value(json!({"display": display, "language": "rust"}))
        .expect("signature deserializes")
}

/// A symbol whose first signature displays `display`.
fn signed_symbol(id: Option<&str>, name: &str, display: &str) -> Symbol {
    Symbol {
        signatures: vec![signature(display)],
        ..symbol(id, name)
    }
}

fn documentation_text(text: &str) -> Documentation {
    Documentation {
        format: DocumentationFormat::Markdown,
        text: text.to_owned(),
    }
}

fn search_hit(target: SearchHitTarget) -> SearchHit {
    SearchHit {
        hit: target,
        score: None,
        matched_by: Vec::new(),
        source: None,
        range: None,
        line: None,
        path: None,
        unit: None,
        traversal_path: None,
        distance: None,
        change: None,
        last_revision: None,
    }
}

fn symbol_target(id: Option<&str>, name: &str) -> SearchHitTarget {
    SearchHitTarget::Symbol {
        symbol: Box::new(symbol(id, name)),
    }
}

/// A symbol hit with the symbol `a.rs/A`, placed at `a.rs` line 1 and matched by name.
fn placed_symbol_hit(symbol: Symbol) -> SearchHit {
    SearchHit {
        matched_by: vec![MatchedField::Name],
        line: Some(1),
        path: Some(project_path("a.rs")),
        ..search_hit(SearchHitTarget::Symbol {
            symbol: Box::new(symbol),
        })
    }
}

fn range(start: u64, end: u64) -> TextRange {
    TextRange { start, end }
}

fn project_path(path: &str) -> ProjectPath {
    ProjectPath(path.to_owned())
}

fn source_unit(unit: &str) -> SourceAddress {
    SourceAddress::parse(unit).expect("source address")
}

fn search_result(
    results: Vec<SearchHit>,
    pagination: Pagination,
    warnings: Vec<ReadWarning>,
) -> SearchResult {
    SearchResult {
        text_revisions: Vec::new(),
        view: None,
        revision: None,
        results,
        pagination,
        warnings,
    }
}

/// An answer of one page that holds all of `results`.
fn only_page(results: Vec<SearchHit>) -> SearchResult {
    search_result(results, pagination(0, 1), Vec::new())
}

fn author() -> CommitAuthor {
    CommitAuthor {
        name: "Alice".to_owned(),
        email: "alice@example.com".to_owned(),
    }
}

fn commit_hit() -> CommitHit {
    CommitHit {
        revision: RevisionId("1f2080e49da12fee4431e6872630509355cd62d1".to_owned()),
        message: "Fix the cache\n\nBody line".to_owned(),
        author: author(),
        timestamp: "2026-08-21T14:03:22+00:00".to_owned(),
        paths: vec![project_path("src/a.rs"), project_path("src/b.rs")],
    }
}

fn commit_target(commit: CommitHit) -> SearchHit {
    search_hit(SearchHitTarget::Commit {
        commit: Box::new(commit),
    })
}

/// Joins `lines` with a line feed after each, the way the writer ends every line.
fn text(lines: &[&str]) -> String {
    let mut joined = lines.join("\n");
    joined.push('\n');
    joined
}

/// A documentation hit whose block sits at `place` (a project path) on `line`, under `headings`.
fn documentation_hit_at(
    place: &str,
    line: u64,
    headings: &[&str],
    symbol: Option<&str>,
) -> DocumentationHit {
    let heading_path: Vec<_> = headings
        .iter()
        .map(|name| json!({"level": 1, "name": name}))
        .collect();
    let mut block = json!({
        "identity": r#"["block","README.md",0,40]"#,
        "source": {"source": {"kind": "project", "path": place}},
        "heading_path": heading_path,
        "range": {"start": 0, "end": 40},
        "line": line,
        "kind": "prose"
    });
    if let Some(symbol) = symbol {
        block["symbol"] = json!(symbol);
    }
    serde_json::from_value(json!({
        "block": block,
        "source": {
            "identity": {"source": {"kind": "project", "path": place}},

            "origin": {"location": "project", "source_kind": "authored"},
            "format": "markdown",
            "media_type": "text/markdown",
            "selection": "workspace",
            "byte_length": 40
        },
        "documentation_revision": "0000000000000001.1"
    }))
    .expect("documentation hit deserializes")
}

fn documentation_hit() -> DocumentationHit {
    documentation_hit_at("docs/guide.md", 1, &["Guide"], None)
}

/// A hop from `a.rs/A` to `b.rs/B` of the given direction, derivation, and confidence.
fn hop(direction: &str, derivation: &str, confidence: Option<f64>) -> GraphHop {
    let mut edge = json!({
        "from": "rift://symbol/rust/app/a#A",
        "kind": "calls",
        "kinds": ["calls"],
        "to": "rift://symbol/rust/app/b#B",
        "providers": ["static"], "derivation": derivation
    });
    if let Some(confidence) = confidence {
        edge["confidence"] = json!(confidence);
    }
    serde_json::from_value(json!({"edge": edge, "direction": direction}))
        .expect("graph hop deserializes")
}

fn graph_hop() -> GraphHop {
    hop("out", "resolution", None)
}

/// One operating failure rendered by the tool boundary.
fn error_data(code: ErrorCode, message: &str) -> ErrorData {
    ErrorData {
        code,
        message: message.to_owned(),
        retry: RetryDirective::Never,
        phase: ErrorPhase::Read,
        diagnostics: Vec::new(),
        limit: None,
        causes: Vec::new(),
    }
}

// Owner examples.

const A_ID: &str = "rift://symbol/rust/app/a#A";

/// The first authored search example with the source of its symbol hit cut to the declaration, as
/// the owner's example shows it. The authored example keeps the doc comment line in that source.
fn owner_search_page() -> SearchResult {
    let mut answer = example::<SearchResult>(0);
    answer.results[0].source = Some(
        "pub fn load_config(path: &Path) -> Result<Config, ConfigError> {\n    let text = std::fs::read_to_string(path)?;\n    parse_config(&text)\n}"
            .to_owned(),
    );
    answer
}

/// The second authored search example with the message body the owner's example shows, which
/// quotes `results` in backticks where the authored message does not.
fn owner_commit_answer() -> SearchResult {
    let mut answer = example::<SearchResult>(1);
    let SearchHitTarget::Commit { commit } = &mut answer.results[0].hit else {
        panic!("the second authored example is a commit hit");
    };
    commit.message = "Page comparisons over every changed path\n\nA comparison keeps every changed path and pages the `results`.\n".to_owned();
    answer
}

#[test]
fn the_owner_search_example_with_two_hits_on_the_first_of_three_pages() {
    golden(
        &owner_search_page(),
        &[
            "2 results",
            "\t[1] pub fn load_config(path: &Path) -> Result<Config, ConfigError>",
            "\t\tsrc/config.rs:10 | name",
            "\t\trift://symbol/rust/app/config#load_config",
            "\t\tLoads the workspace configuration from `rift.toml`.",
            "",
            "\t\tpub fn load_config(path: &Path) -> Result<Config, ConfigError> {",
            "\t\t    let text = std::fs::read_to_string(path)?;",
            "\t\t    parse_config(&text)",
            "\t\t}",
            "\t[2] src/lib.rs:7 | content",
            "\t\t    let config = load_config(&arguments.path)?;",
        ],
    );
}

#[test]
fn the_owner_search_example_with_one_commit_hit() {
    golden(
        &owner_commit_answer(),
        &[
            "1 result",
            "\t9c1d4e7a | Alice <alice@example.com> | 2026-09-22 14:03 +02:00",
            "\tPage comparisons over every changed path",
            "",
            "\tA comparison keeps every changed path and pages the `results`.",
            "",
            "\t2 paths:",
            "\t\tcrates/rift-protocol/src/search.rs",
            "\t\tcrates/rift-server/src/change.rs",
        ],
    );
}

#[test]
fn the_authored_search_examples_render_as_the_layout_shows() {
    golden(
        &example::<SearchResult>(0),
        &[
            "2 results",
            "\t[1] pub fn load_config(path: &Path) -> Result<Config, ConfigError>",
            "\t\tsrc/config.rs:10 | name",
            "\t\trift://symbol/rust/app/config#load_config",
            "\t\tLoads the workspace configuration from `rift.toml`.",
            "",
            "\t\t/// Loads the workspace configuration from `rift.toml`.",
            "\t\tpub fn load_config(path: &Path) -> Result<Config, ConfigError> {",
            "\t\t    let text = std::fs::read_to_string(path)?;",
            "\t\t    parse_config(&text)",
            "\t\t}",
            "\t[2] src/lib.rs:7 | content",
            "\t\t    let config = load_config(&arguments.path)?;",
        ],
    );
    golden(
        &example::<SearchResult>(1),
        &[
            "1 result",
            "\t9c1d4e7a | Alice <alice@example.com> | 2026-09-22 14:03 +02:00",
            "\tPage comparisons over every changed path",
            "",
            "\tA comparison keeps every changed path and pages the results.",
            "",
            "\t2 paths:",
            "\t\tcrates/rift-protocol/src/search.rs",
            "\t\tcrates/rift-server/src/change.rs",
        ],
    );
}

// Header and pages.

#[test]
fn zero_results_write_the_header_alone() {
    let answer = search_result(Vec::new(), pagination(0, 0), Vec::new());
    golden(&answer, &["0 results"]);
}

#[test]
fn one_result_has_no_marker_and_an_indent_of_two_spaces() {
    let hit = SearchHit {
        source: Some("struct A;".to_owned()),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1 | name",
            "\trift://symbol/rust/app/a#A",
            "",
            "\tstruct A;",
        ],
    );
}

#[test]
fn a_history_hit_names_the_last_revision_that_held_it() {
    let hit = SearchHit {
        matched_by: vec![MatchedField::History],
        last_revision: Some(
            Revision::parse("1f2080e49da12fee4431e6872630509355cd62d1").expect("a commit revision"),
        ),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1 | history",
            "\trift://symbol/rust/app/a#A",
            "\tlast revision 1f2080e4",
        ],
    );
}

#[test]
fn several_results_on_one_page_have_markers_and_indent_and_no_page() {
    let first = SearchHit {
        source: Some("struct A {\n\n    x: u8,\n}".to_owned()),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    let second = placed_symbol_hit(symbol(Some("rift://symbol/rust/app/a#B"), "B"));
    golden(
        &only_page(vec![first, second]),
        &[
            "2 results",
            "\t[1] struct A",
            "\t\ta.rs:1 | name",
            "\t\trift://symbol/rust/app/a#A",
            "",
            "\t\tstruct A {",
            "",
            "\t\t    x: u8,",
            "\t\t}",
            "\t[2] struct B",
            "\t\ta.rs:1 | name",
            "\t\trift://symbol/rust/app/a#B",
        ],
    );
}

#[test]
fn the_page_follows_the_page() {
    let item = || placed_symbol_hit(symbol(Some(A_ID), "A"));
    let body = [
        "\tstruct A",
        "\ta.rs:1 | name",
        "\trift://symbol/rust/app/a#A",
    ];
    let page =
        |index: u64, total: u64| search_result(vec![item()], pagination(index, total), Vec::new());
    let expect = |header: &'static str| {
        let mut lines = vec![header];
        lines.extend(body);
        lines
    };
    golden(
        &page(0, 3),
        &expect("1 result | page 1/3, total 30 results"),
    );
    golden(
        &page(1, 3),
        &expect("1 result | page 2/3, total 30 results"),
    );
    golden(
        &page(2, 3),
        &expect("1 result | page 3/3, total 30 results"),
    );
    golden(&page(0, 1), &expect("1 result"));
}

#[test]
fn a_page_past_the_end_names_the_page() {
    golden(
        &search_result(Vec::new(), pagination(5, 3), Vec::new()),
        &["0 results | page 6/3, total 30 results"],
    );
    golden(
        &search_result(Vec::new(), pagination(3, 3), Vec::new()),
        &["0 results | page 4/3, total 30 results"],
    );
    golden(
        &search_result(Vec::new(), pagination(4, 0), Vec::new()),
        &["0 results | page 5/0, total 0 results"],
    );
}

#[test]
fn the_largest_page_renders_without_overflow() {
    let answer = search_result(Vec::new(), pagination(u64::MAX, u64::MAX), Vec::new());
    assert_eq!(
        rendered(&answer),
        format!(
            "0 results | page {}/{}, total {} results\n",
            u64::MAX,
            u64::MAX,
            u64::MAX
        )
    );
}

// Symbol hits.

#[test]
fn a_symbol_hit_names_its_declaration_place_identity_and_summary() {
    let mut symbol = signed_symbol(
        Some("rift://symbol/rust/app/config#load_config"),
        "load_config",
        "pub fn load_config(path: &Path)",
    );
    symbol.visibility = Some("pub".to_owned());
    symbol.documentation = vec![documentation_text(
        "\n  Loads the configuration.  \n\nSecond paragraph.",
    )];
    let hit = SearchHit {
        matched_by: vec![MatchedField::Name, MatchedField::Signature],
        line: Some(10),
        path: Some(project_path("src/config.rs")),
        ..search_hit(SearchHitTarget::Symbol {
            symbol: Box::new(symbol),
        })
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tpub fn load_config(path: &Path)",
            "\tsrc/config.rs:10 | name, signature",
            "\trift://symbol/rust/app/config#load_config",
            "\tLoads the configuration.",
        ],
    );
}

#[test]
fn the_visibility_is_written_once_before_a_declaration_that_lacks_it() {
    let with = |visibility: &str, display: &str| {
        let mut symbol = signed_symbol(Some(A_ID), "run", display);
        symbol.visibility = Some(visibility.to_owned());
        only_page(vec![placed_symbol_hit(symbol)])
    };
    let head = |answer: &SearchResult| {
        rendered(answer)
            .lines()
            .nth(1)
            .and_then(|line| line.strip_prefix("\t"))
            .map(str::to_owned)
    };
    assert_eq!(
        head(&with("pub", "fn run()")).as_deref(),
        Some("pub fn run()")
    );
    assert_eq!(
        head(&with("pub", "pub fn run()")).as_deref(),
        Some("pub fn run()")
    );
    assert_eq!(
        head(&with("pub(crate)", "pub(crate) fn run()")).as_deref(),
        Some("pub(crate) fn run()")
    );
    assert_eq!(
        head(&with("pub", "public_name()")).as_deref(),
        Some("pub public_name()")
    );
    assert_eq!(head(&with("pub", "pub")).as_deref(), Some("pub"));
    assert_eq!(head(&with("", "fn run()")).as_deref(), Some("fn run()"));
}

#[test]
fn a_symbol_without_a_signature_is_visibility_kind_and_name() {
    let mut visible = symbol(Some(A_ID), "A");
    visible.visibility = Some("pub".to_owned());
    let hidden = symbol(Some("rift://symbol/rust/app/a#B"), "B");
    golden(
        &only_page(vec![placed_symbol_hit(visible), placed_symbol_hit(hidden)]),
        &[
            "2 results",
            "\t[1] pub struct A",
            "\t\ta.rs:1 | name",
            "\t\trift://symbol/rust/app/a#A",
            "\t[2] struct B",
            "\t\ta.rs:1 | name",
            "\t\trift://symbol/rust/app/a#B",
        ],
    );
}

#[test]
fn a_symbol_without_an_identity_shows_its_byte_range_when_the_hit_has_one() {
    let ranged = SearchHit {
        range: Some(range(162, 355)),
        ..placed_symbol_hit(symbol(None, "A"))
    };
    let unranged = placed_symbol_hit(symbol(None, "B"));
    golden(
        &only_page(vec![ranged, unranged]),
        &[
            "2 results",
            "\t[1] struct A",
            "\t\ta.rs:1 | name",
            "\t\t162..355",
            "\t[2] struct B",
            "\t\ta.rs:1 | name",
        ],
    );
}

#[test]
fn an_identity_replaces_the_byte_range() {
    let hit = SearchHit {
        range: Some(range(162, 355)),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    let output = rendered(&only_page(vec![hit]));
    assert!(!output.contains("162..355"), "{output}");
}

#[test]
fn a_hit_without_a_place_or_matched_field_writes_no_facts_line() {
    let hit = search_hit(symbol_target(Some(A_ID), "A"));
    golden(
        &only_page(vec![hit]),
        &["1 result", "\tstruct A", "\trift://symbol/rust/app/a#A"],
    );
}

#[test]
fn a_dependency_hit_is_placed_by_its_unit() {
    let unit = "rift://source?namespace=cargo&package=serde&path=lib.rs";
    let with_line = SearchHit {
        unit: Some(source_unit(unit)),
        line: Some(3),
        matched_by: vec![MatchedField::Name],
        ..search_hit(symbol_target(Some(A_ID), "A"))
    };
    let without_line = SearchHit {
        unit: Some(source_unit(unit)),
        ..search_hit(symbol_target(Some("rift://symbol/rust/app/a#B"), "B"))
    };
    golden(
        &only_page(vec![with_line, without_line]),
        &[
            "2 results",
            "\t[1] struct A",
            "\t\trift://source?namespace=cargo&package=serde&path=lib.rs:3 | name",
            "\t\trift://symbol/rust/app/a#A",
            "\t[2] struct B",
            "\t\trift://source?namespace=cargo&package=serde&path=lib.rs",
            "\t\trift://symbol/rust/app/a#B",
        ],
    );
}

#[test]
fn the_score_follows_the_matched_fields_and_the_distance_is_not_written() {
    let hit = SearchHit {
        score: Some(0.8125),
        distance: Some(2),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    let whole = SearchHit {
        score: Some(2.0),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    golden(
        &only_page(vec![hit, whole]),
        &[
            "2 results",
            "\t[1] struct A",
            "\t\ta.rs:1 | name | score 0.8125",
            "\t\trift://symbol/rust/app/a#A",
            "\t[2] struct A",
            "\t\ta.rs:1 | name | score 2",
            "\t\trift://symbol/rust/app/a#A",
        ],
    );
}

fn package(name: &str, version: &str) -> PackageIdentity {
    PackageIdentity {
        manager: "cargo".to_owned(),
        registry: "crates.io".to_owned(),
        name: name.to_owned(),
        version: version.to_owned(),
    }
}

fn origin(
    location: Option<SourceLocationKind>,
    package: Option<PackageIdentity>,
    source_kind: SourceKind,
) -> SymbolOrigin {
    SymbolOrigin {
        location,
        package,
        runtime: None,
        source_kind,
    }
}

/// The third line of the only hit of `answer`, without its indent: the line that lists the
/// facts when there are any.
fn facts_line(symbol: Symbol) -> String {
    let output = rendered(&only_page(vec![SearchHit {
        matched_by: Vec::new(),
        line: None,
        path: None,
        ..placed_symbol_hit(symbol)
    }]));
    let line = output.lines().nth(2).unwrap_or_default();
    line.strip_prefix("\t").unwrap_or(line).to_owned()
}

#[test]
fn every_exceptional_fact_is_written_in_order() {
    let mut everything = symbol(Some(A_ID), "A");
    everything.origin = origin(
        Some(SourceLocationKind::Dependency),
        Some(package("serde", "1.0.0")),
        SourceKind::Generated,
    );
    everything.registry =
        Some(rift_protocol::identity::Registry::parse("crates.io").expect("fixture registry"));
    everything.kinds = vec![SymbolKind::Test, SymbolKind::Deprecated];
    everything.document_local = true;
    let hit = SearchHit {
        score: Some(1.5),
        distance: Some(1),
        unit: Some(source_unit(
            "rift://source?namespace=cargo&package=serde&path=lib.rs",
        )),
        line: Some(3),
        matched_by: vec![MatchedField::Edge],
        ..search_hit(SearchHitTarget::Symbol {
            symbol: Box::new(everything),
        })
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tstruct A",
            "\trift://source?namespace=cargo&package=serde&path=lib.rs:3 | edge | score 1.5 | dependency pkg:cargo/serde@1.0.0 | generated | deprecated | test | document local",
            "\trift://symbol/rust/app/a#A",
        ],
    );
}

#[test]
fn the_origin_is_written_only_when_it_is_not_the_project_default() {
    let facts = |origin: SymbolOrigin| {
        let mut symbol = symbol(Some(A_ID), "A");
        symbol.origin = origin;
        facts_line(symbol)
    };
    let project = Some(SourceLocationKind::Project);
    assert_eq!(
        facts(origin(project, None, SourceKind::Authored)),
        "rift://symbol/rust/app/a#A"
    );
    assert_eq!(
        facts(origin(
            project,
            Some(package("app", "0.1.0")),
            SourceKind::Authored
        )),
        "project app@0.1.0"
    );
    assert_eq!(
        facts(origin(
            project,
            Some(package("serde | core", "1.0.0")),
            SourceKind::Authored
        )),
        "project \"serde | core@1.0.0\""
    );
    assert_eq!(
        facts(origin(
            project,
            Some(package("serde", "1.0: 0")),
            SourceKind::Authored
        )),
        "project \"serde@1.0: 0\""
    );
    assert_eq!(
        facts(origin(
            project,
            Some(package("serde", "1.0:0")),
            SourceKind::Authored
        )),
        "project serde@1.0:0"
    );
    assert_eq!(
        facts(origin(
            Some(SourceLocationKind::Stdlib),
            None,
            SourceKind::Authored
        )),
        "stdlib"
    );
    assert_eq!(
        facts(origin(
            Some(SourceLocationKind::External),
            None,
            SourceKind::Generated
        )),
        "external | generated"
    );
    assert_eq!(
        facts(origin(project, None, SourceKind::Generated)),
        "generated"
    );
    assert_eq!(
        facts(origin(None, None, SourceKind::Synthetic)),
        "synthetic"
    );
    assert_eq!(
        facts(SymbolOrigin {
            location: Some(SourceLocationKind::Stdlib),
            package: None,
            runtime: Some(rift_protocol::read::RuntimeIdentity {
                runtime: "rust".to_owned(),
                version: "1.98.1".to_owned(),
            }),
            source_kind: SourceKind::Authored,
        }),
        "stdlib pkg:stdlib/rust@1.98.1"
    );
    assert_eq!(
        facts(SymbolOrigin {
            location: Some(SourceLocationKind::Stdlib),
            package: None,
            runtime: Some(rift_protocol::read::RuntimeIdentity {
                runtime: "rust".to_owned(),
                version: "1.98".to_owned(),
            }),
            source_kind: SourceKind::Authored,
        }),
        "stdlib rust@1.98",
        "a version no release revision spells keeps its plain form"
    );
}

#[test]
fn deprecated_test_and_document_local_are_written_only_when_they_hold() {
    let mut symbol = symbol(Some(A_ID), "A");
    symbol.kinds = vec![SymbolKind::Type, SymbolKind::Public];
    assert_eq!(facts_line(symbol.clone()), "rift://symbol/rust/app/a#A");
    symbol.kinds.push(SymbolKind::Test);
    assert_eq!(facts_line(symbol.clone()), "test");
    symbol.kinds.push(SymbolKind::Deprecated);
    assert_eq!(facts_line(symbol.clone()), "deprecated | test");
    symbol.document_local = true;
    assert_eq!(facts_line(symbol), "deprecated | test | document local");
}

fn fixture_symbol_fqdn(at: &str) -> String {
    use rift_protocol::identity::SymbolAddress;

    let path = match at {
        LOAD_CONFIG => vec!["app", "config", "load_config"],
        RUN => vec!["app", "app", "run"],
        MAIN => vec!["app", "main", "main"],
        RELOAD_CONFIG => vec!["app", "watch", "reload_config"],
        "src/serve.rs/serve" => vec!["app", "serve", "serve"],
        "src/serve.rs/handle" => vec!["app", "serve", "handle"],
        "src/lib.rs/Config" => vec!["serde", "Config"],
        _ => panic!("the fixture supplies no canonical identity for {at}"),
    };
    let (&name, namespace) = path.split_last().expect("fixture declaration");
    SymbolAddress::new(
        &rust(),
        &rift_protocol::identity::SymbolPath::declaration(
            namespace.iter().map(|name| (*name).to_owned()).collect(),
            vec![name.into()],
        ),
    )
    .expect("the fixture supplies a valid canonical identity")
    .as_str()
    .to_owned()
}

/// A hop over the edge `from` to `to` with the given kinds, followed in `direction`.
fn edge(direction: &str, (from, to): (&str, &str), kinds: &[&str], derivation: &str) -> GraphHop {
    serde_json::from_value(json!({
        "edge": {
            "from": fixture_symbol_fqdn(from),
            "kind": "edge",
            "kinds": kinds,
            "to": fixture_symbol_fqdn(to),
            "providers": ["static"], "derivation": derivation
        },
        "direction": direction
    }))
    .expect("graph hop deserializes")
}

/// A resolved hop against the edge `from` to `to`, which has the kind `kind`.
fn against(from: &str, to: &str, kind: &str) -> GraphHop {
    edge("in", (from, to), &[kind], "resolution")
}

/// A symbol hit at `file/name` declared as `display`, placed at `line` of its file and matched
/// by its edge, that the hops `hops` reached.
fn walked_hit(at: &str, display: &str, line: u64, hops: Vec<GraphHop>) -> SearchHit {
    let (file, name) = at.rsplit_once('/').expect("a symbol is `<file>/<name>`");
    SearchHit {
        matched_by: vec![MatchedField::Edge],
        line: Some(line),
        path: Some(project_path(file)),
        traversal_path: Some(hops),
        ..search_hit(SearchHitTarget::Symbol {
            symbol: Box::new(signed_symbol(Some(&fixture_symbol_fqdn(at)), name, display)),
        })
    }
}

const LOAD_CONFIG: &str = "src/config.rs/load_config";
const RUN: &str = "src/app.rs/run";
const MAIN: &str = "src/main.rs/main";
const RELOAD_CONFIG: &str = "src/watch.rs/reload_config";

/// The hit of `run`, one hop from `load_config`.
fn run_hit() -> SearchHit {
    walked_hit(
        RUN,
        "fn run()",
        20,
        vec![against(RUN, LOAD_CONFIG, "references")],
    )
}

/// The hit of `main`, two hops from `load_config`, through `run`.
fn main_hit() -> SearchHit {
    walked_hit(
        MAIN,
        "async fn main()",
        9,
        vec![
            against(RUN, LOAD_CONFIG, "references"),
            against(MAIN, RUN, "references"),
        ],
    )
}

/// The hit of `reload_config`, one hop from `load_config`.
fn reload_hit() -> SearchHit {
    walked_hit(
        RELOAD_CONFIG,
        "fn reload_config()",
        41,
        vec![against(RELOAD_CONFIG, LOAD_CONFIG, "calls")],
    )
}

/// The hit of `load_config`, outside the walk.
fn load_config_hit() -> SearchHit {
    SearchHit {
        matched_by: vec![MatchedField::Name],
        line: Some(10),
        path: Some(project_path("src/config.rs")),
        ..search_hit(SearchHitTarget::Symbol {
            symbol: Box::new(signed_symbol(
                Some("rift://symbol/rust/app/config#load_config"),
                "load_config",
                "pub fn load_config()",
            )),
        })
    }
}

/// A file hit outside the walk.
fn readme_hit() -> SearchHit {
    SearchHit {
        matched_by: vec![MatchedField::Content],
        line: Some(3),
        path: Some(project_path("README.md")),
        source: Some("Reads configuration".to_owned()),
        ..search_hit(SearchHitTarget::File {
            size: 20,
            languages: Vec::new(),
        })
    }
}

#[test]
fn a_walk_hit_is_one_symbol_under_a_root_that_writes_its_identity() {
    golden(
        &only_page(vec![run_hit()]),
        &[
            "1 result",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn paths_that_share_a_prefix_share_its_kinds_and_children_follow_answer_order() {
    golden(
        &only_page(vec![reload_hit(), main_hit(), run_hit()]),
        &[
            "3 results",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ called (providers: static)",
            "\t\t\tby fn reload_config()",
            "\t\t\tin src/watch.rs:41",
            "\t\t\tat rift://symbol/rust/app/watch#reload_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
            "",
            "\t\t\t↳ referenced (providers: static)",
            "\t\t\t\tby async fn main()",
            "\t\t\t\tin src/main.rs:9",
            "\t\t\t\tat rift://symbol/rust/app/main#main",
        ],
    );
}

#[test]
fn a_middle_symbol_without_a_hit_writes_its_identity_alone() {
    golden(
        &only_page(vec![main_hit()]),
        &[
            "1 result",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tat rift://symbol/rust/app/app#run",
            "",
            "\t\t\t↳ referenced (providers: static)",
            "\t\t\t\tby async fn main()",
            "\t\t\t\tin src/main.rs:9",
            "\t\t\t\tat rift://symbol/rust/app/main#main",
        ],
    );
}

#[test]
fn walk_hits_from_two_starting_symbols_make_two_trees_with_a_blank_line_between() {
    let serve = walked_hit(
        "src/serve.rs/handle",
        "fn handle()",
        5,
        vec![edge(
            "out",
            ("src/serve.rs/serve", "src/serve.rs/handle"),
            &["calls"],
            "resolution",
        )],
    );
    golden(
        &only_page(vec![run_hit(), serve, reload_hit()]),
        &[
            "3 results",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
            "",
            "\t\t↳ called (providers: static)",
            "\t\t\tby fn reload_config()",
            "\t\t\tin src/watch.rs:41",
            "\t\t\tat rift://symbol/rust/app/watch#reload_config",
            "",
            "\tat rift://symbol/rust/app/serve#serve",
            "",
            "\t\t↳ calls (providers: static)",
            "\t\t\tfn handle()",
            "\t\t\tin src/serve.rs:5",
            "\t\t\tat rift://symbol/rust/app/serve#handle",
        ],
    );
}

#[test]
fn one_hit_outside_the_walk_has_no_marker_and_a_blank_line_separates_it_from_the_root() {
    golden(
        &only_page(vec![run_hit(), readme_hit()]),
        &[
            "2 results",
            "\tREADME.md:3 | content",
            "\tReads configuration",
            "",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn several_hits_outside_the_walk_have_markers_that_count_only_them() {
    let loose = placed_symbol_hit(symbol(Some(A_ID), "A"));
    golden(
        &only_page(vec![readme_hit(), run_hit(), loose, main_hit()]),
        &[
            "4 results",
            "\t[1] README.md:3 | content",
            "\t\tReads configuration",
            "\t[2] struct A",
            "\t\ta.rs:1 | name",
            "\t\trift://symbol/rust/app/a#A",
            "",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
            "",
            "\t\t\t↳ referenced (providers: static)",
            "\t\t\t\tby async fn main()",
            "\t\t\t\tin src/main.rs:9",
            "\t\t\t\tat rift://symbol/rust/app/main#main",
        ],
    );
}

#[test]
fn a_hit_outside_the_walk_that_is_the_starting_symbol_becomes_the_root_and_is_no_item() {
    golden(
        &only_page(vec![load_config_hit(), run_hit()]),
        &[
            "2 results",
            "\tpub fn load_config()",
            "\tin src/config.rs:10 | name",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
    golden(
        &only_page(vec![readme_hit(), run_hit(), load_config_hit()]),
        &[
            "3 results",
            "\tREADME.md:3 | content",
            "\tReads configuration",
            "",
            "\tpub fn load_config()",
            "\tin src/config.rs:10 | name",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn a_root_that_is_a_hit_carries_in_and_at_and_an_item_symbol_hit_carries_neither() {
    let item = placed_symbol_hit(symbol(Some(A_ID), "A"));
    golden(
        &only_page(vec![item, load_config_hit(), run_hit()]),
        &[
            "3 results",
            "\tstruct A",
            "\ta.rs:1 | name",
            "\trift://symbol/rust/app/a#A",
            "",
            "\tpub fn load_config()",
            "\tin src/config.rs:10 | name",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn a_root_that_is_a_hit_without_a_location_writes_its_facts_without_in() {
    let root = SearchHit {
        line: None,
        path: None,
        ..load_config_hit()
    };
    golden(
        &only_page(vec![root, run_hit()]),
        &[
            "2 results",
            "\tpub fn load_config()",
            "\tname",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn a_root_that_is_no_hit_is_one_line_at_its_identity() {
    golden(
        &only_page(vec![run_hit()]),
        &[
            "1 result",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn a_walk_symbol_whose_hit_is_not_a_symbol_writes_nothing() {
    let mut out = TextWriter::new();
    let mut lines = super::layout::Lines::walk_symbol(&mut out, 0, None);
    super::search::walk_symbol(&mut lines, &readme_hit(), super::walk::Labels::Root)
        .expect("a hit that is not a symbol writes nothing");
    assert_eq!(out.finish(), String::new());
}

#[test]
fn two_walk_hits_that_reach_one_symbol_under_one_parent_each_get_a_symbol() {
    let again = SearchHit {
        line: Some(21),
        ..run_hit()
    };
    golden(
        &only_page(vec![run_hit(), again]),
        &[
            "2 results",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:21",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn an_outgoing_hop_writes_each_kind_as_its_wire_name_with_spaces() {
    let hop = edge(
        "out",
        (MAIN, RUN),
        &["calls", "has_type", "depends_on"],
        "resolution",
    );
    golden(
        &only_page(vec![walked_hit(RUN, "fn run()", 20, vec![hop])]),
        &[
            "1 result",
            "\tat rift://symbol/rust/app/main#main",
            "",
            "\t\t↳ calls, has type, depends on (providers: static)",
            "\t\t\tfn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn an_incoming_hop_writes_each_kind_read_from_its_target_back_and_the_distance_is_not_written() {
    let hop = edge(
        "in",
        (RUN, LOAD_CONFIG),
        &["calls", "references", "has_type"],
        "resolution",
    );
    let hit = SearchHit {
        distance: Some(1),
        ..walked_hit(RUN, "fn run()", 20, vec![hop])
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ called by, referenced by, type of (providers: static)",
            "\t\t\tfn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn a_heuristic_hop_starts_with_probably_whatever_its_confidence_and_direction() {
    let outgoing = edge("out", (MAIN, RUN), &["implements"], "heuristic");
    let incoming = edge("in", (RUN, LOAD_CONFIG), &["implements"], "heuristic");
    let mut surer = incoming.clone();
    surer.edge.confidence = Some(0.9);
    golden(
        &only_page(vec![
            walked_hit(RUN, "fn run()", 20, vec![outgoing]),
            walked_hit(RUN, "fn run()", 20, vec![incoming]),
            walked_hit(RUN, "fn run()", 20, vec![surer]),
        ]),
        &[
            "3 results",
            "\tat rift://symbol/rust/app/main#main",
            "",
            "\t\t↳ probably implements (providers: static)",
            "\t\t\tfn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
            "",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ probably implemented (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
            "",
            "\t\t↳ probably implemented (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn a_hop_an_external_producer_emitted_names_that_producer_after_its_edge() {
    let mut hop = edge("in", (RUN, LOAD_CONFIG), &["calls"], "resolution");
    hop.edge.producer = Some(
        serde_json::from_value(serde_json::json!({"name": "demo-indexer", "revision": "0.6.1"}))
            .expect("producer"),
    );
    golden(
        &only_page(vec![walked_hit(RUN, "fn run()", 20, vec![hop])]),
        &[
            "1 result",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ called (providers: static) | demo-indexer 0.6.1",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

/// Each kind with the words an incoming hop writes for it.
const INCOMING_WORDS: [(&str, &str); 29] = [
    ("contains", "contained by"),
    ("declares", "declared by"),
    ("augments", "augmented by"),
    ("references", "referenced by"),
    ("calls", "called by"),
    ("constructs", "constructed by"),
    ("reads", "read by"),
    ("writes", "written by"),
    ("imports", "imported by"),
    ("exports", "exported by"),
    ("extends", "extended by"),
    ("implements", "implemented by"),
    ("has_type", "type of"),
    ("overrides", "overridden by"),
    ("aliases", "aliased by"),
    ("generates", "generated by"),
    ("depends_on", "dependency of"),
    ("annotated_by", "annotates"),
    ("throws", "thrown by"),
    ("catches", "caught by"),
    ("bounded_by", "bounds"),
    ("instantiates", "instantiated by"),
    ("specializes", "specialized by"),
    ("overloads", "overloaded by"),
    ("mixes_in", "mixed in by"),
    ("embeds", "embedded by"),
    ("tests", "tested by"),
    ("configures", "configured by"),
    ("binds", "bound by"),
];

#[test]
fn the_by_word_moves_to_the_declaration_line_only_when_every_kind_phrase_ends_in_it() {
    let hit = |kinds: &[&str], derivation: &str| {
        walked_hit(
            RUN,
            "fn run()",
            20,
            vec![edge("in", (RUN, LOAD_CONFIG), kinds, derivation)],
        )
    };
    let root = "\tat rift://symbol/rust/app/config#load_config";
    let tail = [
        "\t\t\tin src/app.rs:20",
        "\t\t\tat rift://symbol/rust/app/app#run",
    ];
    let written = |head: &str, declaration: &str, hit: SearchHit| {
        let mut expected = vec!["1 result", root, "", head, declaration];
        expected.extend(tail);
        golden(&only_page(vec![hit]), &expected);
    };
    written(
        "\t\t↳ called, referenced (providers: static)",
        "\t\t\tby fn run()",
        hit(&["calls", "references"], "resolution"),
    );
    written(
        "\t\t↳ called by, type of (providers: static)",
        "\t\t\tfn run()",
        hit(&["calls", "has_type"], "resolution"),
    );
    written(
        "\t\t↳ probably called (providers: static)",
        "\t\t\tby fn run()",
        hit(&["calls"], "heuristic"),
    );
    written(
        "\t\t↳ annotates (providers: static)",
        "\t\t\tfn run()",
        hit(&["annotated_by"], "resolution"),
    );
}

#[test]
fn an_outgoing_hop_moves_by_for_annotated_by_and_writes_calls_whole() {
    let walked = |kind: &str| {
        walked_hit(
            RUN,
            "fn run()",
            20,
            vec![edge("out", (MAIN, RUN), &[kind], "resolution")],
        )
    };
    let tail = [
        "\t\t\tin src/app.rs:20",
        "\t\t\tat rift://symbol/rust/app/app#run",
    ];
    let mut calls = vec![
        "1 result",
        "\tat rift://symbol/rust/app/main#main",
        "",
        "\t\t↳ calls (providers: static)",
        "\t\t\tfn run()",
    ];
    calls.extend(tail);
    golden(&only_page(vec![walked("calls")]), &calls);
    let mut annotated = vec![
        "1 result",
        "\tat rift://symbol/rust/app/main#main",
        "",
        "\t\t↳ annotated (providers: static)",
        "\t\t\tby fn run()",
    ];
    annotated.extend(tail);
    golden(&only_page(vec![walked("annotated_by")]), &annotated);
}

#[test]
fn a_symbol_without_a_location_writes_its_facts_without_in() {
    let hit = SearchHit {
        line: None,
        path: None,
        matched_by: vec![MatchedField::Edge, MatchedField::Name],
        ..run_hit()
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tname",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn copied_source_keeps_its_own_leading_spaces_and_empty_lines_after_the_indent() {
    let source = "  two spaces\n\n\tone tab\n    four spaces";
    let walk_hit = SearchHit {
        source: Some(source.to_owned()),
        ..run_hit()
    };
    golden(
        &only_page(vec![walk_hit]),
        &[
            "1 result",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
            "",
            "\t\t\t  two spaces",
            "",
            "\t\t\t\tone tab",
            "\t\t\t    four spaces",
        ],
    );
    let item = SearchHit {
        source: Some(source.to_owned()),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    golden(
        &only_page(vec![item]),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1 | name",
            "\trift://symbol/rust/app/a#A",
            "",
            "\t  two spaces",
            "",
            "\t\tone tab",
            "\t    four spaces",
        ],
    );
}

#[test]
fn the_indent_unit_is_one_tab() {
    assert_eq!(INDENT_UNIT, "\t");
}

#[test]
fn no_line_of_a_sample_of_each_tool_starts_with_a_space() {
    let mut texts = vec![
        rendered(&example::<SearchResult>(0)),
        rendered(&error_data(ErrorCode::InternalError, "first")),
        rendered(&search_result(
            vec![readme_hit(), main_hit(), reload_hit()],
            pagination(0, 1),
            vec![ReadWarning::GlobalAccessDisabled],
        )),
    ];
    texts.extend(examples_of::<SearchResult>().iter().map(rendered));
    for text in texts {
        for line in text.lines() {
            assert!(
                !line.starts_with(' '),
                "a line starts with a space: {line:?} in {text}"
            );
        }
    }
}

#[test]
fn an_incoming_hop_reads_every_kind_as_the_table_says() {
    assert_eq!(INCOMING_WORDS.len(), EdgeKind::VARIANTS.len());
    for kind in EdgeKind::VARIANTS {
        let wire = kind.as_ref();
        let Some((_, words)) = INCOMING_WORDS.iter().find(|(name, _)| *name == wire) else {
            panic!("the table has no row for {wire}");
        };
        let hit = walked_hit(RUN, "fn run()", 20, vec![against(RUN, LOAD_CONFIG, wire)]);
        // A phrase that ends in ` by` moves it to the declaration line.
        let (head, declaration) = match words.strip_suffix(" by") {
            Some(stem) => (
                format!("\t\t↳ {stem} (providers: static)"),
                "\t\t\tby fn run()",
            ),
            None => (
                format!("\t\t↳ {words} (providers: static)"),
                "\t\t\tfn run()",
            ),
        };
        golden(
            &only_page(vec![hit]),
            &[
                "1 result",
                "\tat rift://symbol/rust/app/config#load_config",
                "",
                &head,
                declaration,
                "\t\t\tin src/app.rs:20",
                "\t\t\tat rift://symbol/rust/app/app#run",
            ],
        );
    }
}

#[test]
fn a_symbol_writes_every_line_of_a_symbol_hit_at_its_further_line_indent() {
    let mut everything = signed_symbol(
        Some("rift://symbol/rust/serde#Config"),
        "Config",
        "struct Config",
    );
    everything.origin = origin(
        Some(SourceLocationKind::Dependency),
        Some(package("serde", "1.0.0")),
        SourceKind::Generated,
    );
    everything.registry =
        Some(rift_protocol::identity::Registry::parse("crates.io").expect("fixture registry"));
    everything.kinds = vec![SymbolKind::Test, SymbolKind::Deprecated];
    everything.document_local = true;
    everything.documentation = vec![documentation_text("Settings of a run.\n\nMore.")];
    let hit = SearchHit {
        score: Some(1.5),
        matched_by: vec![MatchedField::Edge, MatchedField::Name],
        unit: Some(source_unit(
            "rift://source?namespace=cargo&package=serde&path=lib.rs",
        )),
        line: Some(3),
        source: Some("struct Config {\n\n    a: u8,\n}".to_owned()),
        change: Some(change_record(
            rift_protocol::change::ChangeKind::Modified,
            Some("old/lib.rs"),
            Some("new/lib.rs"),
        )),
        traversal_path: Some(vec![edge(
            "out",
            (RUN, "src/lib.rs/Config"),
            &["constructs"],
            "resolution",
        )]),
        ..search_hit(SearchHitTarget::Symbol {
            symbol: Box::new(everything),
        })
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tat rift://symbol/rust/app/app#run",
            "",
            "\t\t↳ constructs (providers: static)",
            "\t\t\tstruct Config",
            "\t\t\tin rift://source?namespace=cargo&package=serde&path=lib.rs:3 | name | score 1.5 | dependency pkg:cargo/serde@1.0.0 | generated | deprecated | test | document local",
            "\t\t\tat rift://symbol/rust/serde#Config",
            "\t\t\tSettings of a run.",
            "\t\t\tmodified | rift://source?namespace=local&path=old/lib.rs | rift://source?namespace=local&path=new/lib.rs",
            "",
            "\t\t\tstruct Config {",
            "",
            "\t\t\t    a: u8,",
            "\t\t\t}",
        ],
    );
}

#[test]
fn the_edge_field_is_left_out_of_a_symbol_and_every_other_field_stays() {
    let only = SearchHit {
        score: Some(2.0),
        ..run_hit()
    };
    let named = SearchHit {
        matched_by: vec![MatchedField::Edge, MatchedField::Name],
        ..reload_hit()
    };
    let bare = SearchHit {
        line: None,
        path: None,
        ..main_hit()
    };
    golden(
        &only_page(vec![only, named, bare]),
        &[
            "3 results",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20 | score 2",
            "\t\t\tat rift://symbol/rust/app/app#run",
            "",
            "\t\t\t↳ referenced (providers: static)",
            "\t\t\t\tby async fn main()",
            "\t\t\t\tat rift://symbol/rust/app/main#main",
            "",
            "\t\t↳ called (providers: static)",
            "\t\t\tby fn reload_config()",
            "\t\t\tin src/watch.rs:41 | name",
            "\t\t\tat rift://symbol/rust/app/watch#reload_config",
        ],
    );
}

#[test]
fn an_item_keeps_the_edge_field_among_its_matched_fields() {
    let item = SearchHit {
        traversal_path: None,
        ..run_hit()
    };
    golden(
        &only_page(vec![item]),
        &[
            "1 result",
            "\tfn run()",
            "\tsrc/app.rs:20 | edge",
            "\trift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn a_hit_of_another_target_with_a_traversal_path_stays_an_item() {
    let file = SearchHit {
        traversal_path: Some(vec![graph_hop()]),
        ..readme_hit()
    };
    golden(
        &only_page(vec![file, run_hit()]),
        &[
            "2 results",
            "\tREADME.md:3 | content",
            "\tReads configuration",
            "",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/rust/app/app#run",
        ],
    );
}

#[test]
fn a_traversal_without_hops_is_an_item() {
    let hit = SearchHit {
        traversal_path: Some(Vec::new()),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1 | name",
            "\trift://symbol/rust/app/a#A",
        ],
    );
}

#[test]
fn warnings_leave_the_edge_tree_text_unchanged() {
    let answer = search_result(
        vec![readme_hit(), main_hit()],
        pagination(0, 1),
        vec![ReadWarning::GlobalAccessDisabled],
    );
    golden(
        &answer,
        &[
            "2 results",
            "\tREADME.md:3 | content",
            "\tReads configuration",
            "",
            "\tat rift://symbol/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tat rift://symbol/rust/app/app#run",
            "",
            "\t\t\t↳ referenced (providers: static)",
            "\t\t\t\tby async fn main()",
            "\t\t\t\tin src/main.rs:9",
            "\t\t\t\tat rift://symbol/rust/app/main#main",
        ],
    );
}

fn change_record(
    kind: rift_protocol::change::ChangeKind,
    before: Option<&str>,
    after: Option<&str>,
) -> rift_protocol::change::ContributionChange {
    use rift_protocol::{
        change::{ChangeIdentity, ContributionChange},
        identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress},
    };
    let identity = |path: &str| ChangeIdentity {
        fqdn: Some(SymbolAddress::parse("rift://symbol/rust/app#A").expect("public address")),
        source: SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path.to_owned()))
            .build()
            .expect("source"),
        line: None,
        binding: None,
    };
    ContributionChange {
        submodule: None,
        unreadable_file: None,
        unreadable_folder: None,
        kind,
        before: before.map(identity),
        after: after.map(identity),
    }
}

fn changed(
    kind: rift_protocol::change::ChangeKind,
    base: Option<&str>,
    head: Option<&str>,
) -> SearchHit {
    SearchHit {
        change: Some(change_record(kind, base, head)),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    }
}

#[test]
fn a_change_writes_its_kind_and_the_path_when_the_declaration_moved() {
    let hits = vec![
        changed(
            rift_protocol::change::ChangeKind::Modified,
            Some("old/a.rs"),
            Some("new/a.rs"),
        ),
        changed(
            rift_protocol::change::ChangeKind::Modified,
            Some("a.rs"),
            Some("a.rs"),
        ),
        changed(rift_protocol::change::ChangeKind::Added, None, Some("a.rs")),
        changed(
            rift_protocol::change::ChangeKind::Removed,
            Some("gone/a.rs"),
            None,
        ),
        changed(rift_protocol::change::ChangeKind::Modified, None, None),
        changed(
            rift_protocol::change::ChangeKind::Added,
            None,
            Some("new/a.rs"),
        ),
    ];
    let output = rendered(&only_page(hits));
    assert_no_trailing_space(&output);
    let changes: Vec<&str> = output
        .lines()
        .filter(|line| {
            ["\t\tmodified", "\t\tadded", "\t\tremoved"]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .collect();
    assert_eq!(
        changes,
        [
            "\t\tmodified | rift://source?namespace=local&path=old/a.rs | rift://source?namespace=local&path=new/a.rs",
            "\t\tmodified | rift://source?namespace=local&path=a.rs | rift://source?namespace=local&path=a.rs",
            "\t\tadded | rift://source?namespace=local&path=a.rs",
            "\t\tremoved | rift://source?namespace=local&path=gone/a.rs",
            "\t\tmodified",
            "\t\tadded | rift://source?namespace=local&path=new/a.rs",
        ]
    );
}

#[test]
fn source_follows_a_blank_line_after_the_last_fact_of_a_symbol_hit() {
    let hit = SearchHit {
        source: Some("struct A;".to_owned()),
        ..changed(
            rift_protocol::change::ChangeKind::Modified,
            Some("old/a.rs"),
            Some("a.rs"),
        )
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1 | name",
            "\trift://symbol/rust/app/a#A",
            "\tmodified | rift://source?namespace=local&path=old/a.rs | rift://source?namespace=local&path=a.rs",
            "",
            "\tstruct A;",
        ],
    );
}

#[test]
fn an_empty_source_of_a_symbol_hit_is_one_empty_line_after_the_blank_line() {
    let present = SearchHit {
        source: Some(String::new()),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    let missing = placed_symbol_hit(symbol(Some(A_ID), "A"));
    let with_empty = rendered(&only_page(vec![present]));
    let without = rendered(&only_page(vec![missing]));
    assert_eq!(with_empty, format!("{without}\n\n"));
    assert!(with_empty.ends_with("rift://symbol/rust/app/a#A\n\n\n"));
}

// File, syntax element, and documentation hits.

#[test]
fn a_file_hit_writes_its_place_and_the_source_directly_under_it() {
    let by_path = SearchHit {
        matched_by: vec![MatchedField::Content],
        line: Some(7),
        path: Some(project_path("src/lib.rs")),
        source: Some("line one\nline two".to_owned()),
        score: Some(3.0),
        ..search_hit(SearchHitTarget::File {
            size: 241,
            languages: vec![rust()],
        })
    };
    let by_unit = SearchHit {
        matched_by: vec![MatchedField::Path],
        unit: Some(source_unit(
            "rift://source?namespace=cargo&package=serde&path=lib.rs",
        )),
        ..search_hit(SearchHitTarget::File {
            size: 0,
            languages: Vec::new(),
        })
    };
    let bare = search_hit(SearchHitTarget::File {
        size: 3,
        languages: Vec::new(),
    });
    golden(
        &only_page(vec![by_path, by_unit, bare]),
        &[
            "3 results",
            "\t[1] src/lib.rs:7 | content | score 3",
            "\t\tline one",
            "\t\tline two",
            "\t[2] rift://source?namespace=cargo&package=serde&path=lib.rs | path",
            "\t[3]",
        ],
    );
}

#[test]
fn a_documentation_hit_is_headed_by_its_heading_path() {
    let documented = SearchHit {
        matched_by: vec![MatchedField::Documentation],
        score: Some(1.5),
        source: Some("body\n\nmore".to_owned()),
        ..search_hit(SearchHitTarget::Documentation {
            documentation: Box::new(documentation_hit_at(
                "docs/guide.md",
                12,
                &["Guide", "Install", "Linux"],
                Some(A_ID),
            )),
        })
    };
    let plain = SearchHit {
        matched_by: vec![MatchedField::Documentation],
        ..search_hit(SearchHitTarget::Documentation {
            documentation: Box::new(documentation_hit_at("README.md", 1, &[], None)),
        })
    };
    golden(
        &only_page(vec![documented, plain]),
        &[
            "2 results",
            "\t[1] Guide > Install > Linux",
            "\t\tdocs/guide.md:12 | documentation | score 1.5",
            "\t\trift://symbol/rust/app/a#A",
            "\t\tbody",
            "",
            "\t\tmore",
            "\t[2] documentation",
            "\t\tREADME.md:1 | documentation",
        ],
    );
}

#[test]
fn a_documentation_hit_in_a_package_is_placed_by_its_source_unit() {
    let mut hit = documentation_hit();
    hit.block.source.source = rift_protocol::documentation::DocumentationSourceIdentity::Package {
        unit: source_unit("rift://source?namespace=cargo&package=serde&path=README.md"),
    };
    let answer = only_page(vec![SearchHit {
        matched_by: vec![MatchedField::Documentation],
        ..search_hit(SearchHitTarget::Documentation {
            documentation: Box::new(hit),
        })
    }]);
    golden(
        &answer,
        &[
            "1 result",
            "\tGuide",
            "\trift://source?namespace=cargo&package=serde&path=README.md:1 | documentation",
        ],
    );
}

// Commit hits.

fn commit_answer(commit: CommitHit) -> SearchResult {
    only_page(vec![commit_target(commit)])
}

#[test]
fn a_commit_with_a_subject_alone_and_no_paths_is_one_line_and_the_subject() {
    let commit = CommitHit {
        message: "Fix the cache".to_owned(),
        paths: Vec::new(),
        ..commit_hit()
    };
    golden(
        &commit_answer(commit),
        &[
            "1 result",
            "\t1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\tFix the cache",
        ],
    );
}

#[test]
fn a_commit_with_a_body_writes_it_after_a_blank_line_and_the_paths_after_another() {
    golden(
        &commit_answer(commit_hit()),
        &[
            "1 result",
            "\t1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\tFix the cache",
            "",
            "\tBody line",
            "",
            "\t2 paths:",
            "\t\tsrc/a.rs",
            "\t\tsrc/b.rs",
        ],
    );
}

#[test]
fn a_commit_among_several_hits_has_marker_indent_and_empty_blank_lines() {
    let first = CommitHit {
        message: "Fix the cache\n\nBody line\n\n\nSecond paragraph\n\n".to_owned(),
        ..commit_hit()
    };
    let second = CommitHit {
        revision: RevisionId("2e3f4a5b6c7d8e9f".to_owned()),
        message: "Other".to_owned(),
        paths: Vec::new(),
        ..commit_hit()
    };
    golden(
        &only_page(vec![commit_target(first), commit_target(second)]),
        &[
            "2 results",
            "\t[1] 1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\t\tFix the cache",
            "",
            "\t\tBody line",
            "",
            "",
            "\t\tSecond paragraph",
            "",
            "\t\t2 paths:",
            "\t\t\tsrc/a.rs",
            "\t\t\tsrc/b.rs",
            "\t[2] 2e3f4a5b | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\t\tOther",
        ],
    );
}

#[test]
fn a_full_commit_message_ends_directly_after_its_body() {
    let with_body = CommitHit {
        paths: Vec::new(),
        ..commit_hit()
    };
    let subject_only = CommitHit {
        message: "Fix the cache".to_owned(),
        paths: Vec::new(),
        ..commit_hit()
    };
    golden(
        &only_page(vec![commit_target(with_body), commit_target(subject_only)]),
        &[
            "2 results",
            "\t[1] 1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\t\tFix the cache",
            "",
            "\t\tBody line",
            "\t[2] 1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\t\tFix the cache",
        ],
    );
}

#[test]
fn all_commit_paths_are_labelled_and_missing_paths_write_no_label() {
    let truncated = CommitHit {
        message: "Fix".to_owned(),
        ..commit_hit()
    };
    golden(
        &commit_answer(truncated),
        &[
            "1 result",
            "\t1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\tFix",
            "",
            "\t2 paths:",
            "\t\tsrc/a.rs",
            "\t\tsrc/b.rs",
        ],
    );
    let none = CommitHit {
        message: "Fix".to_owned(),
        paths: Vec::new(),
        ..commit_hit()
    };
    golden(
        &commit_answer(none),
        &[
            "1 result",
            "\t1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\tFix",
        ],
    );
}

#[test]
fn the_timestamp_is_cut_to_date_hour_minute_and_offset_when_it_has_the_rfc_3339_shape() {
    assert_eq!(
        moment_of("2026-09-22T14:03:11+02:00"),
        "2026-09-22 14:03 +02:00"
    );
    assert_eq!(moment_of("2026-09-22T14:03:11Z"), "2026-09-22 14:03 Z");
    assert_eq!(
        moment_of("2026-09-22T14:03:11.250-05:30"),
        "2026-09-22 14:03 -05:30"
    );
    for malformed in [
        "",
        "yesterday",
        "2026-09-22",
        "2026-09-22 14:03:11Z",
        "2026-09-22T14:03:11",
        "2026-09-22T14:03:11+0200",
        "2026-09-22T14:03:11.Z",
        "2026-09-22T14:03:11+02:0x",
        "2026-09-22T14:03:11ZZ",
        "2026-09-2xT14:03:11Z",
        "2026-09-22T14:03:1é+02:00",
    ] {
        assert_eq!(moment_of(malformed), malformed);
    }
}

#[test]
fn a_commit_timestamp_with_z_or_with_a_malformed_shape_renders_as_the_rule_says() {
    let zulu = CommitHit {
        timestamp: "2026-09-22T14:03:11Z".to_owned(),
        message: "Fix".to_owned(),
        paths: Vec::new(),
        ..commit_hit()
    };
    let malformed = CommitHit {
        timestamp: "last tuesday".to_owned(),
        ..zulu.clone()
    };
    golden(
        &only_page(vec![commit_target(zulu), commit_target(malformed)]),
        &[
            "2 results",
            "\t[1] 1f2080e4 | Alice <alice@example.com> | 2026-09-22 14:03 Z",
            "\t\tFix",
            "\t[2] 1f2080e4 | Alice <alice@example.com> | last tuesday",
            "\t\tFix",
        ],
    );
}

#[test]
fn only_a_lowercase_hex_value_of_eight_characters_or_more_is_cut_to_eight() {
    assert_eq!(
        cut_hash("1f2080e49da12fee4431e6872630509355cd62d1"),
        "1f2080e4"
    );
    assert_eq!(cut_hash("1f2080e4"), "1f2080e4");
    assert_eq!(cut_hash("1f2080e"), "1f2080e");
    assert_eq!(cut_hash("main"), "main");
    assert_eq!(cut_hash("main^2"), "main^2");
    assert_eq!(cut_hash("1F2080E49DA1"), "1F2080E49DA1");
    assert_eq!(cut_hash("1f2080e49dag"), "1f2080e49dag");
    assert_eq!(
        cut_hash("rift://symbol/rust/app/a#A"),
        "rift://symbol/rust/app/a#A"
    );
    assert_eq!(cut_hash(""), "");
}

#[test]
fn a_revision_that_is_not_hex_is_written_unchanged_and_a_hex_one_is_cut() {
    let branch = CommitHit {
        revision: RevisionId("release/v1.2".to_owned()),
        message: "Fix".to_owned(),
        paths: Vec::new(),
        ..commit_hit()
    };
    let hex = CommitHit {
        revision: RevisionId("0123456789abcdef".to_owned()),
        ..branch.clone()
    };
    let output = rendered(&only_page(vec![commit_target(branch), commit_target(hex)]));
    assert!(output.contains("[1] release/v1.2 | "), "{output}");
    assert!(output.contains("[2] 01234567 | "), "{output}");
}

#[test]
fn the_score_of_a_commit_hit_ends_its_first_line() {
    let hit = SearchHit {
        score: Some(0.5),
        ..commit_target(CommitHit {
            message: "Fix".to_owned(),
            paths: Vec::new(),
            ..commit_hit()
        })
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\t1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00 | score 0.5",
            "\tFix",
        ],
    );
}

// Control characters and source bytes.

#[test]
fn control_characters_in_single_line_facts_are_written_as_escapes() {
    let mut symbol = signed_symbol(
        Some("rift://symbol/rust/app/a#A"),
        "A",
        "fn a(\n\tx: u8)\r\u{1b}\u{7f}",
    );
    symbol.documentation = vec![documentation_text("\u{0}first\u{8}\nsecond")];
    let hit = SearchHit {
        path: Some(project_path("dir\ttab/a.rs")),
        ..placed_symbol_hit(symbol)
    };
    let commit = CommitHit {
        message: "Subject\r\n\u{1b}[31m\n\nBody keeps\ttabs".to_owned(),
        author: CommitAuthor {
            name: "Al\nice".to_owned(),
            email: "a\u{85}@example.com".to_owned(),
        },
        paths: vec![project_path("p\nq")],
        ..commit_hit()
    };
    let output = rendered(&only_page(vec![hit, commit_target(commit)]));
    assert_no_trailing_space(&output);
    assert!(
        output.contains("\n\t[1] fn a(\\n\\tx: u8)\\r\\u{1b}\\u{7f}\n"),
        "{output}"
    );
    assert!(
        output.contains("\n\t\tdir\\ttab/a.rs:1 | name\n"),
        "{output}"
    );
    assert!(output.contains("\n\t\t\\u{0}first\\u{8}\n"), "{output}");
    assert!(
        output.contains("Al\\nice <a\\u{85}@example.com>"),
        "{output}"
    );
    assert!(output.contains("\n\t\tSubject\\r\n"), "{output}");
    assert!(output.contains("\n\t\t\tp\\nq\n"), "{output}");
    assert!(output.contains("\n\t\tBody keeps\ttabs\n"), "{output}");
}

#[test]
fn multi_line_source_keeps_its_bytes() {
    let source = "fn a() {\n\tlet x = \"q\";\r\n\n    // tail  \n}\n\n";
    let hit = SearchHit {
        source: Some(source.to_owned()),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    let output = rendered(&only_page(vec![hit]));
    let prefix = "1 result\n\tstruct A\n\ta.rs:1 | name\n\trift://symbol/rust/app/a#A\n\n";
    let written = output
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix('\n'))
        .expect("source closes the single item");
    assert_eq!(unindented(written), source);
}

/// `written` with the one-level indent of a single item removed from every non-empty line.
fn unindented(written: &str) -> String {
    let lines: Vec<&str> = written
        .split('\n')
        .map(|line| {
            let unindented = line.strip_prefix("\t");
            assert!(
                unindented.is_some() || line.is_empty(),
                "a source line lost its indent: {line:?}"
            );
            unindented.unwrap_or(line)
        })
        .collect();
    lines.join("\n")
}

#[test]
fn multi_line_source_of_several_items_loses_only_the_two_level_indent() {
    let source = "a\n\n  b\n";
    let items: Vec<SearchHit> = (0..2)
        .map(|_| SearchHit {
            source: Some(source.to_owned()),
            ..search_hit(SearchHitTarget::File {
                size: 1,
                languages: Vec::new(),
            })
        })
        .collect();
    golden(
        &only_page(items),
        &[
            "2 results",
            "\t[1]",
            "\t\ta",
            "",
            "\t\t  b",
            "",
            "\t[2]",
            "\t\ta",
            "",
            "\t\t  b",
            "",
        ],
    );
}

// Wire names.

#[test]
fn wire_names_are_the_serde_spellings_of_unit_variants() {
    let every = [
        MatchedField::Name,
        MatchedField::Signature,
        MatchedField::Documentation,
        MatchedField::Content,
        MatchedField::Ranked,
        MatchedField::Path,
        MatchedField::Edge,
        MatchedField::Change,
    ];
    assert_eq!(
        wire_names(&every).as_deref(),
        Ok("name, signature, documentation, content, ranked, path, edge, change")
    );
    assert_eq!(wire_names::<MatchedField>(&[]).as_deref(), Ok(""));
    assert_eq!(spaced_name(&EdgeKind::HasType).as_deref(), Ok("has type"));
    assert_eq!(
        wire_name(&SourceLocationKind::Stdlib).as_deref(),
        Ok("stdlib")
    );
    for not_a_name in [wire_name(&7_u8), wire_name(&Some(1_u8)), wire_name(&["a"])] {
        assert_eq!(
            not_a_name,
            Err(TextError::Unsupported("enum without a unit wire name"))
        );
    }
}

#[test]
fn one_path_is_counted_in_the_singular() {
    let commit = CommitHit {
        message: "Fix".to_owned(),
        paths: vec![project_path("src/a.rs")],
        ..commit_hit()
    };
    golden(
        &commit_answer(commit),
        &[
            "1 result",
            "\t1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\tFix",
            "",
            "\t1 path:",
            "\t\tsrc/a.rs",
        ],
    );
}

// symbols answers.

#[test]
fn a_search_value_holding_a_delimiter_is_quoted_and_others_stay_bare() {
    let mut moved = changed(
        rift_protocol::change::ChangeKind::Modified,
        Some("old: a.rs"),
        Some("new | a.rs"),
    );
    moved.path = Some(project_path("src/a | b.rs"));
    let mut bare = placed_symbol_hit(symbol(Some(A_ID), "A"));
    bare.path = Some(project_path("src/a:b|c.rs"));
    let commit = CommitHit {
        message: "Fix".to_owned(),
        author: CommitAuthor {
            name: "Ops: bot".to_owned(),
            email: "ops@example.com".to_owned(),
        },
        timestamp: "day 1 | noon".to_owned(),
        paths: Vec::new(),
        ..commit_hit()
    };
    golden(
        &only_page(vec![moved, bare, commit_target(commit)]),
        &[
            "3 results",
            "\t[1] struct A",
            "\t\t\"src/a | b.rs:1\" | name",
            "\t\trift://symbol/rust/app/a#A",
            "\t\tmodified | rift://source?namespace=local&path=old:%20a.rs | rift://source?namespace=local&path=new%20%7C%20a.rs",
            "\t[2] struct A",
            "\t\tsrc/a:b|c.rs:1 | name",
            "\t\trift://symbol/rust/app/a#A",
            "\t[3] 1f2080e4 | \"Ops: bot <ops@example.com>\" | \"day 1 | noon\"",
            "\t\tFix",
        ],
    );
}

#[test]
fn a_map_pattern_holding_a_delimiter_is_quoted_and_others_stay_bare() {
    let map: WorkspaceMap = serde_json::from_value(json!({
        "revision": "3f9a1c2e",
        "languages": [{"language": "python", "files": 1, "symbols": 2,
            "enabled": true, "execution": false, "syntax": true,
            "include": ["src/a | b/**"], "exclude": ["docs: old/**", "a:b|c/**"]}]
    }))
    .expect("the map fixture deserializes");
    golden(
        &map,
        &[
            "workspace map",
            "languages:",
            "\tpython: 1 file | 2 symbols",
            "\t\tinclude: \"src/a | b/**\"",
            "\t\texclude: \"docs: old/**\", a:b|c/**",
            "\t\tenabled: true",
            "\t\tsyntax: true",
            "\t\texecution: false",
        ],
    );
}

/// One symbol's declarations and the source read that places their syntax.
struct SyntaxFixture {
    fqdn: SymbolAddress,
    revision: Revision,
    declarations: Vec<rift_protocol::read::SourceExcerpt>,
    read: rift_protocol::source_bytes::SourceRead,
    pagination: Pagination,
    warnings: Vec<ReadWarning>,
}

/// A struct declaration of `src/config.rs` with its source read.
fn syntax_fixture() -> SyntaxFixture {
    const TEXT: &str = "pub struct Config {\n    pub root: std::path::PathBuf,\n}";
    const UNIT: &str = "rift://source?namespace=local&path=src/config.rs";
    let element = |index: u64, parent: Option<u64>, kind: &str, start: u64, end: u64| {
        json!({
            "unit": UNIT, "contribution": format!("{UNIT}#105-160"), "index": index,
            "parent": parent, "kind": kind, "language": "rust",
            "range": {"start": start, "end": end},
        })
    };
    let read = serde_json::from_value(json!({
        "contents": [{"uri": format!("{UNIT}#105-160"), "mimeType": "text/plain", "text": TEXT}],
        "syntax": [
            element(40, None, "struct_item", 105, 160),
            element(41, Some(40), "visibility_modifier", 105, 108),
            element(42, Some(40), "type_identifier", 116, 122),
            element(43, Some(40), "field_declaration_list", 123, 160),
            element(44, Some(43), "field_declaration", 129, 157),
            element(45, Some(44), "visibility_modifier", 129, 132),
            element(46, Some(44), "field_identifier", 133, 137),
            element(47, Some(44), "scoped_type_identifier", 139, 157),
            element(48, Some(47), "scoped_identifier", 139, 148),
            element(49, Some(48), "identifier", 139, 142),
            element(50, Some(48), "identifier", 144, 148),
            element(51, Some(47), "type_identifier", 150, 157),
        ],
    }))
    .expect("source read fixture");
    SyntaxFixture {
        fqdn: SymbolAddress::parse("rift://symbol/rust/app/config#Config")
            .expect("canonical symbol FQDN"),
        revision: Revision::parse("4e1b6c1ab5d6ddbd.1764460800000123").expect("tree revision"),
        declarations: vec![rift_protocol::read::SourceExcerpt {
            span: rift_protocol::read::SourceUnitSpan {
                unit: SourceAddress::local_file("src/config.rs").expect("local file"),
                range: range(105, 160),
            },
            text: TEXT.to_owned(),
        }],
        read,
        pagination: Pagination::new(1, 10, 1),
        warnings: Vec::new(),
    }
}

fn syntax_query(fixture: &SyntaxFixture) -> super::QueryOutput {
    use rift_protocol::query::{QueryAnswer, QueryReadResult, QueryResult};
    use rift_search::sparql::{
        GraphDataset, GraphLimits, GraphQuery, QueryCancellation, RevisionIri, SyntaxLocation,
    };
    let limits = GraphLimits::default();
    let mut dataset = GraphDataset::builder(limits);
    let revision = RevisionIri::of(&fixture.revision).expect("syntax revision");
    let count = fixture.read.syntax.as_ref().map_or(0, Vec::len);
    for declaration in &fixture.declarations {
        dataset
            .insert_contribution_syntax(
                &fixture.fqdn,
                &revision,
                SyntaxLocation {
                    unit: &declaration.span.unit,
                    range: &declaration.span.range,
                },
                &fixture.read,
                true,
            )
            .expect("syntax facts");
    }
    let query = GraphQuery::parse(
        "SELECT ?symbol ?contribution ?index ?kind ?language ?source ?unit ?start ?end ?parent { ?element a :SyntaxElement; :of ?symbol; :contribution ?contribution; :index ?index; :kind ?kind; :language ?language; :source ?source; :range [ :unit ?unit; :start ?start; :end ?end ] OPTIONAL { ?element :parent ?parent_element . ?parent_element :index ?parent } } ORDER BY ?unit ?start ?index", &limits
    ).expect("syntax output query");
    let answer: QueryAnswer = dataset
        .build()
        .evaluate(&query, &QueryCancellation::new())
        .expect("syntax query answer")
        .expect("one resolution")
        .into();
    let QueryAnswer::Bindings { bindings, .. } = &answer else {
        panic!("syntax rows")
    };
    assert_eq!(
        bindings.len(),
        count,
        "measurement retains every syntax element"
    );
    assert!(bindings.iter().all(|row| row.contains_key("source")));
    QueryReadResult::Results(Box::new(QueryResult {
        contexts: Vec::new(),
        context: None,
        answer,
        view: None,
        pagination: Some(Pagination::new(1, count as u64, count as u64)),
        revision: Some(fixture.revision.clone()),
        warnings: fixture.warnings.clone(),
    }))
    .into()
}

fn source_symbols(fixture: &SyntaxFixture) -> rift_protocol::mcp_symbol::SymbolsResult {
    use rift_protocol::symbol_read::{
        CandidateSymbol, SymbolCandidate, SymbolCandidatesResult, SymbolSource,
    };
    let logical = symbol(Some(fixture.fqdn.as_str()), "load_config");
    let sources = fixture
        .declarations
        .iter()
        .map(|declaration| SymbolSource {
            uri: declaration
                .span
                .unit
                .with_range(declaration.span.range.clone())
                .expect("source address"),
            language: logical.language.clone(),
            origin: logical.origin.clone(),
            line: None,
            visibility: None,
            signatures: vec![
                serde_json::from_value(
                    serde_json::json!({"display":declaration.text,"language":logical.language}),
                )
                .expect("source signature"),
            ],
            documentation: logical.documentation.clone(),
            preview: Some(declaration.text.clone()),
            lines: Some(1),
        })
        .collect();
    presented(rift_protocol::mcp_symbol::SymbolCandidateReads {
        context: None,
        revision: rift_protocol::revision::Revision::tree("aaaaaaaaaaaaaaaa.1").expect("tree"),
        symbols: vec![SymbolCandidatesResult {
            fqdn: fixture.fqdn.clone(),
            candidates: vec![SymbolCandidate {
                symbol: CandidateSymbol {
                    fqdn: fixture.fqdn.clone(),
                    name: logical.name,
                    kind: logical.kind,
                    kinds: logical.kinds,
                },
                binding: None,
                sources,
            }],
            pagination: fixture.pagination.clone(),
            undeclared: false,
            library: None,
            unreadable: None,
            closest: Vec::new(),
        }],
        warnings: fixture.warnings.clone(),
    })
}

/// The `symbols` answer that presents `reads` with every part included.
fn presented(
    reads: rift_protocol::mcp_symbol::SymbolCandidateReads,
) -> rift_protocol::mcp_symbol::SymbolsResult {
    let symbols = reads
        .symbols
        .iter()
        .map(|read| read.fqdn.clone())
        .collect::<Vec<_>>();
    let params: rift_protocol::mcp_symbol::SymbolsParams =
        serde_json::from_value(json!({ "symbol": symbols })).expect("symbols arguments");
    rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params)
}

/// The `symbols` answer of the one read `read`.
fn presented_one(
    read: rift_protocol::symbol_read::SymbolCandidatesResult,
) -> rift_protocol::mcp_symbol::SymbolsResult {
    presented(rift_protocol::mcp_symbol::SymbolCandidateReads {
        context: None,
        revision: tree_revision(),
        symbols: vec![read],
        warnings: Vec::new(),
    })
}

// Symbol source answers.

#[test]
fn contributions_render_declaration_location_and_source_without_an_empty_edges_heading() {
    let answer = syntax_fixture();
    let text = rendered(&source_symbols(&answer));
    let declaration = &answer.declarations[0];
    assert!(
        text.contains(&format!(
            "path=src/config.rs#{}-{}",
            declaration.span.range.start, declaration.span.range.end
        )),
        "{text}"
    );
    for line in declaration.text.lines() {
        assert!(text.contains(line), "{text}");
    }
    assert!(text.contains("rift://source?namespace=local&"), "{text}");
    assert!(!text.contains("edges:"), "{text}");
    assert!(!text.contains("index "), "{text}");
}

#[test]
fn a_long_preview_ends_with_the_lines_left_and_the_call_that_reads_them() {
    let mut response = source_symbols(&syntax_fixture());
    let source = &mut response.symbols[0].sources[0];
    source.preview = Some(vec!["line"; 100].join("\n"));
    source.lines = Some(5012);
    let address = source.source.to_string();
    let text = rendered(&response);
    assert!(
        text.ends_with(&format!(
            "      4,912 more lines: call `sources` with {address}\n"
        )),
        "{text}"
    );
    let source = &mut response.symbols[0].sources[0];
    source.preview = Some(["line"; 3].join("\n"));
    source.lines = Some(3);
    assert!(!rendered(&response).contains("more lines"));
}

#[test]
fn contributions_render_empty_declarations_and_continuation() {
    let mut answer = syntax_fixture();
    answer.declarations.clear();
    answer.pagination = Pagination::new(2, 10, 20);
    let response = source_symbols(&answer);
    assert_eq!(
        serde_json::to_value(&response).expect("source response")["symbols"][0]["page"],
        json!(2)
    );
    let text = rendered(&response);
    assert!(!text.contains("source:"));
    assert!(text.contains("sources (2/2):"), "{text}");
}

#[test]
fn a_failure_without_limit_or_causes_is_one_entry_with_its_message() {
    let error = error_data(ErrorCode::InvalidRequest, "expected `limit` of at least 1");
    golden(
        &error,
        &["error - invalid request", "expected `limit` of at least 1"],
    );
}

#[test]
fn a_failure_writes_the_limit_and_each_cause_on_flat_lines() {
    let mut error = error_data(ErrorCode::LimitExceeded, "the request crosses a limit");
    error.limit = Some(LimitEvidence {
        field: "source.files".to_owned(),
        limit: 10,
        required: 11,
    });
    let cause = |code, message: &str, retry| ErrorCause {
        code,
        message: message.to_owned(),
        retry,
    };
    error.causes = vec![
        cause(
            ErrorCode::LimitExceeded,
            "the index build crossed it",
            RetryDirective::Never,
        ),
        cause(
            ErrorCode::LimitExceeded,
            "a retry may pass",
            RetryDirective::SameRequest,
        ),
        cause(
            ErrorCode::StorageFailure,
            "the store refused",
            RetryDirective::Never,
        ),
        cause(
            ErrorCode::InternalError,
            "task failed",
            RetryDirective::OperatorAction,
        ),
    ];
    golden(
        &error,
        &[
            "error - limit exceeded",
            "the request crosses a limit",
            "limit source.files: 11 over 10",
            "cause - limit exceeded",
            "the index build crossed it",
            "cause - limit exceeded",
            "a retry may pass",
            "cause - storage failure",
            "the store refused",
            "cause - internal error",
            "task failed",
        ],
    );
}

#[test]
fn a_failure_with_one_cause_and_no_limit_writes_two_entries_and_no_limit_line() {
    let mut error = error_data(ErrorCode::StorageFailure, "the store refused");
    error.retry = RetryDirective::SameRequest;
    error.causes = vec![ErrorCause {
        code: ErrorCode::StorageFailure,
        message: "disk full".to_owned(),
        retry: RetryDirective::SameRequest,
    }];
    golden(
        &error,
        &[
            "error - storage failure",
            "the store refused",
            "cause - storage failure",
            "disk full",
        ],
    );
}

/// A message that lists rows, such as the worktrees a context may name, prints one line per
/// row; other control characters stay visible inside their line.
#[test]
fn a_failure_message_prints_one_line_per_line_feed() {
    let error = error_data(
        ErrorCode::InternalError,
        "first\n\nerror cancelled\t \u{1b}",
    );
    golden(
        &error,
        &[
            "error - internal error",
            "first",
            "",
            "error cancelled\\t \\u{1b}",
        ],
    );
}

#[test]
fn a_failure_with_an_empty_message_writes_its_head_and_no_message_entry() {
    golden(
        &error_data(ErrorCode::InternalError, ""),
        &["error - internal error"],
    );
}

/// A diagnostic context with the given severity, code, span, and position.
fn diagnostic(
    severity: &str,
    code: Option<&str>,
    unit: Option<&str>,
    at: (u64, u64),
) -> DiagnosticContext {
    let mut finding = json!({
        "severity": severity, "message": "mismatched types\nexpected `u8`",
        "reliability": "reliable", "continuation": "repairable"
    });
    if let Some(code) = code {
        finding["code"] = json!(code);
    }
    if let Some(unit) = unit {
        finding["span"] = json!({"unit": unit, "range": {"start": 1, "end": 2}});
    }
    let mut context = json!({"source": "provider", "diagnostic": finding});
    if at.0 > 0 {
        context["line"] = json!(at.0);
    }
    if at.1 > 0 {
        context["column"] = json!(at.1);
    }
    serde_json::from_value(context).expect("diagnostic context deserializes")
}

#[test]
fn diagnostics_follow_the_message_and_the_limit_one_compiler_style_line_each() {
    let mut error = error_data(
        ErrorCode::CapabilityUnavailable,
        "the provider reported findings",
    );
    error.limit = Some(LimitEvidence {
        field: "diagnostics".to_owned(),
        limit: 4,
        required: 5,
    });
    error.causes = vec![ErrorCause {
        code: ErrorCode::CapabilityUnavailable,
        message: "no engine".to_owned(),
        retry: RetryDirective::Never,
    }];
    error.diagnostics = vec![
        diagnostic(
            "error",
            Some("E0308"),
            Some("rift://source?namespace=local&path=src/lib.rs"),
            (3, 9),
        ),
        diagnostic(
            "warning",
            None,
            Some("rift://source?namespace=local&path=src/a%20b.rs"),
            (7, 0),
        ),
        diagnostic(
            "hint",
            None,
            Some("rift://source?namespace=local&path=src/lib.rs"),
            (0, 0),
        ),
        diagnostic("info", Some("W1"), None, (0, 0)),
    ];
    golden(
        &error,
        &[
            "error - capability unavailable",
            "the provider reported findings",
            "limit diagnostics: 5 over 4",
            "error[E0308] src/lib.rs:3:9: mismatched types\\nexpected `u8`",
            "warning src/a b.rs:7: mismatched types\\nexpected `u8`",
            "hint src/lib.rs: mismatched types\\nexpected `u8`",
            "info[W1]: mismatched types\\nexpected `u8`",
            "cause - capability unavailable",
            "no engine",
        ],
    );
}

// Addresses.

#[test]
fn identities_are_written_whole_and_hashes_are_cut() {
    let symbol_fqdn = "rift://symbol/rust/rift_server/read#ReadService/read_source";
    let unit = "rift://source?namespace=local&path=packages/@scope/name/package.json";
    let mut hit = search_hit(symbol_target(Some(symbol_fqdn), "ReadService"));
    hit.unit = Some(source_unit(unit));
    let search = rendered(&only_page(vec![hit]));
    let entry = |text: &str| format!("\t{text}");
    assert!(
        search.lines().any(|line| line == entry(symbol_fqdn)),
        "{search}"
    );
    assert!(search.lines().any(|line| line == entry(unit)), "{search}");
    let mut answer = syntax_fixture();
    answer.fqdn = SymbolAddress::parse(symbol_fqdn).expect("canonical symbol FQDN");
    let contributions = rendered(&source_symbols(&answer));
    assert!(
        contributions.lines().next().is_some_and(
            |title| title == "rift://symbol/rust/rift_server/read#ReadService/read_source"
        ),
        "{contributions}"
    );
    let mut commit = commit_hit();
    commit.revision = RevisionId("main^2".to_owned());
    let by_branch = rendered(&commit_answer(commit));
    assert!(by_branch.contains("\n\tmain^2 | "), "{by_branch}");
}

/// Byte length stands in for model tokens: the repository carries no tokenizer, so this checks
/// bytes only, and the token measurement lives in the change report.
#[test]
fn the_compact_text_of_every_authored_example_is_shorter_in_bytes_than_its_json_text() {
    assert_text_shorter_than_json::<SearchResult>();
    let answer = source_symbols(&syntax_fixture());
    assert!(rendered(&answer).len() < serde_json::to_string(&answer).expect("source answer").len());
}

// StatsAlloc is used only by this ignored measurement; run it alone in a release build.
#[global_allocator]
static ALLOCATOR: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;

/// Counts process-wide allocation and reallocation requests while `work` runs.
fn counted<R>(work: impl FnOnce() -> R) -> (stats_alloc::Stats, R) {
    let region = stats_alloc::Region::new(ALLOCATOR);
    let value = work();
    (region.change(), value)
}

#[derive(Clone, Copy)]
struct AllocationSample {
    answer: &'static str,
    example: u64,
    representation: &'static str,
    counts: stats_alloc::Stats,
    content_bytes: u64,
    structured_content_bytes: u64,
    combined_response_bytes: u64,
}

fn record_allocation_sample(sample: AllocationSample) {
    let AllocationSample {
        answer,
        example,
        representation,
        counts,
        content_bytes,
        structured_content_bytes,
        combined_response_bytes,
    } = sample;
    rift_tracing::info!(
        target: "rift_mcp::output::render_tests",
        measurement = "output allocation",
        answer,
        example,
        representation,
        allocations = u64::try_from(counts.allocations).expect("allocation count fits u64"),
        deallocations = u64::try_from(counts.deallocations).expect("deallocation count fits u64"),
        reallocations = u64::try_from(counts.reallocations).expect("reallocation count fits u64"),
        bytes_allocated = u64::try_from(counts.bytes_allocated).expect("allocation bytes fit u64"),
        bytes_deallocated =
            u64::try_from(counts.bytes_deallocated).expect("deallocation bytes fit u64"),
        bytes_reallocated =
            i64::try_from(counts.bytes_reallocated).expect("reallocation bytes fit i64"),
        content_bytes,
        structured_content_bytes,
        combined_response_bytes,
        "output allocation measurement"
    );
}

fn measure_allocations<T>(answer_name: &'static str)
where
    T: Render + Serialize + DeserializeOwned + JsonSchema + Clone,
{
    measure_answers(answer_name, examples_of::<T>());
}

fn measure_answers<T: Render + Serialize + Clone>(answer_name: &'static str, answers: Vec<T>) {
    use rmcp::handler::server::tool::IntoCallToolResult as _;
    use rmcp::model::CallToolResponse;
    let mut samples = Vec::with_capacity(answers.len() * 4);
    for (index, answer) in answers.into_iter().enumerate() {
        let example = u64::try_from(index).expect("example index fits u64");
        let (counts, text) = counted(|| rendered(&answer));
        samples.push(AllocationSample {
            answer: answer_name,
            example,
            representation: "text",
            counts,
            content_bytes: u64::try_from(text.len()).expect("content bytes fit u64"),
            structured_content_bytes: 0,
            combined_response_bytes: 0,
        });
        drop(text);

        let (counts, json) = counted(|| serde_json::to_string(&answer).expect("answer serializes"));
        samples.push(AllocationSample {
            answer: answer_name,
            example,
            representation: "json_string",
            counts,
            content_bytes: 0,
            structured_content_bytes: u64::try_from(json.len())
                .expect("structured content bytes fit u64"),
            combined_response_bytes: 0,
        });
        drop(json);

        let (counts, value) = counted(|| serde_json::to_value(&answer).expect("answer serializes"));
        let structured_content_bytes = serde_json::to_vec(&value)
            .expect("structured content serializes")
            .len();
        samples.push(AllocationSample {
            answer: answer_name,
            example,
            representation: "json_value",
            counts,
            content_bytes: 0,
            structured_content_bytes: u64::try_from(structured_content_bytes)
                .expect("structured content bytes fit u64"),
            combined_response_bytes: 0,
        });
        drop(value);

        let owned = answer.clone();
        let (counts, result) =
            counted(
                || match crate::output::Json(owned).into_call_tool_result() {
                    Ok(CallToolResponse::Complete(result)) => result,
                    _ => panic!("authored answer completes"),
                },
            );
        let content_bytes: usize = result
            .content
            .iter()
            .map(|content| {
                content
                    .as_text()
                    .expect("compact content is text")
                    .text
                    .len()
            })
            .sum();
        let structured_content = result
            .structured_content
            .as_ref()
            .expect("full output keeps structured content");
        let structured_content_bytes = serde_json::to_vec(structured_content)
            .expect("structured content serializes")
            .len();
        let combined_response_bytes = serde_json::to_vec(&result)
            .expect("tool result serializes")
            .len();
        samples.push(AllocationSample {
            answer: answer_name,
            example,
            representation: "call_tool_result",
            counts,
            content_bytes: u64::try_from(content_bytes).expect("content bytes fit u64"),
            structured_content_bytes: u64::try_from(structured_content_bytes)
                .expect("structured content bytes fit u64"),
            combined_response_bytes: u64::try_from(combined_response_bytes)
                .expect("response bytes fit u64"),
        });
        drop(result);
    }
    for sample in samples {
        record_allocation_sample(sample);
    }
}

#[test]
#[ignore = "an allocation measurement; run alone in a release build"]
fn output_allocation_cost() {
    // Trigger test-process OTLP setup before any allocation region begins.
    rift_tracing::info!(
        target: "rift_mcp::output::render_tests",
        measurement = "output allocation",
        "output allocation measurement started"
    );

    measure_allocations::<SearchResult>("search");
    measure_answers("symbols_sources", vec![source_symbols(&syntax_fixture())]);
    measure_answers("search_syntax", vec![syntax_query(&syntax_fixture())]);
}

#[test]
fn canonical_symbol_render_keeps_source_less_object_without_physical_bindings() {
    let answer =
        candidate_example("rift://source?namespace=stdlib&runtime=rust&revision=1.98&key=A");
    let text = rendered(&presented_one(answer));
    assert!(text.contains("rift://symbol/rust/app/a#A"), "{text}");
    assert!(text.contains("key=A"), "{text}");
    assert!(!text.contains("path="), "{text}");
}

fn candidate_example(uri: &str) -> rift_protocol::symbol_read::SymbolCandidatesResult {
    serde_json::from_value(serde_json::json!({
        "fqdn":"rift://symbol/rust/app/a#A",
        "candidates":[{"symbol":{"fqdn":"rift://symbol/rust/app/a#A","name":"A","kind":"struct"},
            "binding":{"module":"app"}, "sources":[{"uri":uri,"language":"rust","origin":{"location":"project","source_kind":"authored"},
                "signatures":[{"display":"struct A;","language":"rust"}],"documentation":[{"format":"plain","text":"A source."}]}]}],
        "pagination":{"page":2,"pages":2,"max_results":1,"total":2}
    })).expect("candidate fixture")
}

#[test]
fn canonical_symbol_render_keeps_location_and_documentation() {
    let answer = candidate_example(
        "rift://source?namespace=local&project=local&worktree=local&path=a.rs#0-9",
    );
    let text = rendered(&presented_one(answer));
    assert_eq!(text.lines().nth(1), Some("sources (2/2):"), "{text}");
    assert!(text.contains("path=a.rs#0-9 :"), "{text}");
    assert!(text.contains("doc: A source."), "{text}");
    assert_no_trailing_space(&text);
}

#[test]
fn local_symbols_render_plural_sources_with_one_based_pages() {
    let uri = "rift://source?namespace=local&path=a.rs#0-9";
    for page in [1, 2] {
        let mut candidate = candidate_example(uri);
        let rift_protocol::symbol_read::SymbolCandidatesResult { pagination, .. } = &mut candidate;
        pagination.page = page;
        let answer = presented_one(candidate);
        let wire = serde_json::to_value(&answer).expect("symbols response");
        golden(
            &answer,
            &[
                "rift://symbol/rust/app/a#A",
                &format!("sources ({page}/2):"),
                &format!("  {uri} :"),
                "    doc: A source.",
            ],
        );
        assert_eq!(
            serde_json::to_value(&answer).expect("unchanged response"),
            wire
        );
        assert_eq!(wire["symbols"][0]["page"], page);
        assert_eq!(wire["symbols"][0]["pages"], 2);
    }
}

#[test]
fn symbols_render_each_source_with_requested_metadata() {
    let mut answer = candidate_example("rift://source?namespace=local&path=a.rs#0-9");
    let rift_protocol::symbol_read::SymbolCandidatesResult { candidates, .. } = &mut answer;
    let mut source = candidates[0].sources[0].clone();
    source.uri = rift_protocol::identity::SourceAddress::parse(
        "rift://source?namespace=local&path=b.rs#0-9",
    )
    .expect("second source");
    candidates[0].sources.push(source);
    let uris = candidates[0]
        .sources
        .iter()
        .map(|source| source.uri.to_string())
        .collect::<Vec<_>>();
    let text = rendered(&presented_one(answer));
    assert_eq!(text.matches("doc: A source.").count(), 2);
    for uri in uris {
        assert!(text.contains(&uri), "{text}");
    }
    assert_no_trailing_space(&text);
}

/// The edges answer of the docs example, as the JSON of the mock holds it.
fn config_edges() -> rift_protocol::mcp_edges::EdgesToolResult {
    let at = |source: &str, line: u32, derivation: &str| json!([{"source": format!("rift://source?namespace=local&path={source}"), "line": line, "derivation": derivation}]);
    let item = |kind: &str, name: &str, place: Option<(&str, u32)>, at: serde_json::Value| {
        let mut item =
            json!({"kind": kind, "symbol": format!("rift://symbol/rust/{name}"), "at": at});
        if let Some((path, line)) = place {
            item["path"] = json!(path);
            item["line"] = json!(line);
        }
        item
    };
    serde_json::from_value(json!({
        "context": {"value": "worktree=.", "worktree": "/work/example-project", "branch": "main"},
        "symbols": [{
            "symbol": "rift://symbol/rust/example_project/config#load_config",
            "edges": {
                "in": {"total": 2, "items": [
                    item("calls", "example_project/config#load_default_config", Some(("src/config.rs", 17)), at("src/config.rs#478-513", 18, "resolution")),
                    item("contains", "example_project/config", Some(("src/lib.rs", 1)), at("src/config.rs#225-236", 11, "syntax")),
                ]},
                "out": {"total": 6, "items": [
                    item("calls", "example_project/config#parse_config", Some(("src/config.rs", 21)), at("src/config.rs#334-359", 13, "resolution")),
                    item("calls", "std/fs#read_to_string", None, at("src/config.rs#298-327", 12, "syntax")),
                    item("has_type", "example_project/config#Config", Some(("src/config.rs", 6)), at("src/config.rs#260-266", 11, "resolution")),
                    item("has_type", "example_project/error#ConfigError", Some(("src/error.rs", 2)), at("src/config.rs#268-279", 11, "resolution")),
                    item("has_type", "core/result#Result", None, at("src/config.rs#253-280", 11, "syntax")),
                    item("has_type", "std/path#Path", None, at("src/config.rs#244-248", 11, "syntax")),
                ]},
            },
            "page": 1,
            "pages": 1,
        }],
    }))
    .expect("the edges mock")
}

/// The mock with the global index on: three outgoing rows name a file and the release of the
/// standard library.
fn config_edges_with_the_global_index() -> rift_protocol::mcp_edges::EdgesToolResult {
    let mut answer = config_edges();
    let placed = [
        ("std/fs#read_to_string", "std/src/fs.rs", 382),
        ("core/result#Result", "core/src/result.rs", 557),
        ("std/path#Path", "std/src/path.rs", 2356),
    ];
    for item in &mut answer.symbols[0]
        .edges
        .outgoing
        .as_mut()
        .expect("outgoing edges")
        .items
    {
        let name = item.symbol.as_str().replace("rift://symbol/rust/", "");
        if let Some((_, path, line)) = placed.iter().find(|(symbol, _, _)| *symbol == name) {
            item.path = Some((*path).to_owned());
            item.line = Some(*line);
            item.release = Some("stdlib/rust@1.98.1".to_owned());
            item.at[0].derivation = rift_protocol::read::EdgeDerivation::Resolution;
        }
    }
    answer
}

#[test]
fn edges_text_of_the_mock_with_the_global_index() {
    golden(
        &config_edges_with_the_global_index(),
        &[
            "rift://symbol/rust/example_project/config#load_config",
            "context: worktree=. (main worktree)",
            "",
            "edges:",
            "  in 2/2:",
            "    calls    | rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17                             | at src/config.rs:18",
            "    contains | rift://symbol/rust/example_project/config                     | src/lib.rs:1                                 | at src/config.rs:11",
            "  out 6/6:",
            "    calls    | rift://symbol/rust/example_project/config#parse_config        | src/config.rs:21                             | at src/config.rs:13",
            "    calls    | rift://symbol/rust/std/fs#read_to_string                      | std/src/fs.rs:382 in stdlib/rust@1.98.1      | at src/config.rs:12",
            "    has_type | rift://symbol/rust/example_project/config#Config              | src/config.rs:6                              | at src/config.rs:11",
            "    has_type | rift://symbol/rust/example_project/error#ConfigError          | src/error.rs:2                               | at src/config.rs:11",
            "    has_type | rift://symbol/rust/core/result#Result                         | core/src/result.rs:557 in stdlib/rust@1.98.1 | at src/config.rs:11",
            "    has_type | rift://symbol/rust/std/path#Path                              | std/src/path.rs:2356 in stdlib/rust@1.98.1   | at src/config.rs:11",
        ],
    );
}

#[test]
fn the_release_of_a_row_is_in_the_structured_answer() {
    let structured =
        serde_json::to_value(config_edges_with_the_global_index()).expect("answer serializes");
    let row = &structured["symbols"][0]["edges"]["out"]["items"][1];
    assert_eq!(row["path"], "std/src/fs.rs");
    assert_eq!(row["line"], 382);
    assert_eq!(row["release"], "stdlib/rust@1.98.1");
    assert!(structured.get("warnings").is_none());
}

#[test]
fn edges_text_of_the_mock_with_the_global_index_off() {
    let mut answer = config_edges();
    answer.warnings =
        vec![rift_protocol::mcp_edges::EdgeWarning::GlobalAccessDisabled { targets: 3 }];
    golden(
        &answer,
        &[
            "rift://symbol/rust/example_project/config#load_config",
            "context: worktree=. (main worktree)",
            "",
            "edges:",
            "  in 2/2:",
            "    calls    | rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17 | at src/config.rs:18",
            "    contains | rift://symbol/rust/example_project/config                     | src/lib.rs:1     | at src/config.rs:11",
            "  out 6/6:",
            "    calls    | rift://symbol/rust/example_project/config#parse_config        | src/config.rs:21 | at src/config.rs:13",
            "    calls    | rift://symbol/rust/std/fs#read_to_string                      |                  | at src/config.rs:12",
            "    has_type | rift://symbol/rust/example_project/config#Config              | src/config.rs:6  | at src/config.rs:11",
            "    has_type | rift://symbol/rust/example_project/error#ConfigError          | src/error.rs:2   | at src/config.rs:11",
            "    has_type | rift://symbol/rust/core/result#Result                         |                  | at src/config.rs:11",
            "    has_type | rift://symbol/rust/std/path#Path                              |                  | at src/config.rs:11",
            "warnings:",
            "  global_access_disabled: 3 standard library targets have no source; set [global] enabled = true",
        ],
    );
}

#[test]
fn a_failed_request_names_its_class_and_a_single_target_is_singular() {
    use rift_protocol::mcp_edges::EdgeWarning;
    use rift_protocol::read::GlobalFailureClass;
    let mut answer = config_edges();
    answer.warnings = vec![EdgeWarning::GlobalApiUnavailable {
        targets: 1,
        failure_class: GlobalFailureClass::Timeout,
    }];
    let text = rendered(&answer);
    assert!(
        text.ends_with(
            "warnings:\n  global_api_unavailable: 1 standard library target has no source; the global index request failed: timeout\n"
        ),
        "{text}"
    );
}

#[test]
fn targets_the_global_index_had_not_answered_name_what_to_do() {
    use rift_protocol::mcp_edges::EdgeWarning;
    let mut answer = config_edges();
    answer.warnings = vec![EdgeWarning::GlobalAnswerPending { targets: 2 }];
    let text = rendered(&answer);
    assert!(
        text.ends_with(
            "warnings:\n  global_answer_pending: 2 library targets have no source; the global index had not answered yet, ask again\n"
        ),
        "{text}"
    );
}

#[test]
fn edges_text_of_the_second_page_counts_the_direction_alone() {
    let mut answer = config_edges();
    let entry = &mut answer.symbols[0];
    entry.page = 2;
    entry.pages = 15;
    entry.edges.outgoing = None;
    let incoming = entry.edges.incoming.as_mut().expect("incoming edges");
    incoming.total = 148;
    incoming.first = Some(11);
    let both = rendered(&answer);
    assert!(both.contains("\n  in 11-12/148:\n"), "{both}");
    let incoming = answer.symbols[0]
        .edges
        .incoming
        .as_mut()
        .expect("incoming edges");
    incoming.items.truncate(1);
    incoming.items[0].at[0].line = Some(58);
    golden(
        &answer,
        &[
            "rift://symbol/rust/example_project/config#load_config",
            "context: worktree=. (main worktree)",
            "",
            "edges:",
            "  in 11/148:",
            "    calls | rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17 | at src/config.rs:58",
        ],
    );
}

#[test]
fn an_edge_names_the_source_it_reaches_and_the_tool_that_found_it() {
    let answer: rift_protocol::mcp_edges::EdgesToolResult = serde_json::from_value(json!({
        "symbols": [{
            "symbol": "rift://symbol/java/app/App#run",
            "edges": {"out": {"total": 1, "items": [{
                "kind": "calls",
                "symbol": "rift://symbol/java/app/Parser#parse",
                "path": "src/Parser.java",
                "line": 30,
                "target": "rift://source?namespace=local&path=src/Parser.java#400-520",
                "at": [{"source": "rift://source?namespace=local&path=src/App.java#100-300", "line": 12, "derivation": "resolution"}],
                "providers": ["static", "lsp"]
            }]}},
            "page": 1,
            "pages": 1
        }]
    }))
    .expect("an edges answer");
    let text = rendered(&answer);
    assert!(
        text.contains("\n  out 1/1:\n    calls | rift://symbol/java/app/Parser#parse | src/Parser.java:30 | at src/App.java:12 to src/Parser.java:30 | found by lsp, static\n"),
        "{text}"
    );
    assert_no_trailing_space(&text);
}

#[test]
fn a_page_past_the_last_edge_names_the_page_and_the_totals() {
    let answer: rift_protocol::mcp_edges::EdgesToolResult = serde_json::from_value(json!({
        "context": {"value": "worktree=.", "worktree": "/work/example-project", "branch": "main"},
        "symbols": [{
            "symbol": "rift://symbol/rust/example_project/config#load_config",
            "edges": {"in": {"total": 2, "items": []}, "out": {"total": 6, "items": []}},
            "page": 9,
            "pages": 1,
        }],
    }))
    .expect("an edges answer");
    golden(
        &answer,
        &[
            "rift://symbol/rust/example_project/config#load_config",
            "context: worktree=. (main worktree)",
            "",
            "edges (9/1):",
            "  in 0/2:",
            "  out 0/6:",
        ],
    );
}

#[test]
fn a_missing_symbol_names_the_closest_symbols_in_text() {
    use rift_protocol::{identity::SymbolAddress, symbol_read::SymbolCandidatesResult};
    let address = |text: &str| SymbolAddress::parse(text).expect("public address");
    let answer = presented(rift_protocol::mcp_symbol::SymbolCandidateReads {
        context: Some(answer_context("worktree=.")),
        revision: tree_revision(),
        symbols: vec![SymbolCandidatesResult {
            fqdn: address("rift://symbol/rust/docs_example#beacn"),
            candidates: Vec::new(),
            pagination: Pagination::new(1, 10, 0),
            undeclared: false,
            library: None,
            unreadable: None,
            closest: vec![
                address("rift://symbol/rust/docs_example#beacon"),
                address("rift://symbol/rust/docs_example#data_dir"),
            ],
        }],
        warnings: Vec::new(),
    });
    golden(
        &answer,
        &[
            "rift://symbol/rust/docs_example#beacn does not exist. Closest:",
            "context: worktree=. (main worktree)",
            "",
            "rift://symbol/rust/docs_example#beacon",
            "rift://symbol/rust/docs_example#data_dir",
        ],
    );
}

#[test]
fn a_missing_symbol_in_edges_names_the_closest_symbols_in_text() {
    let answer: rift_protocol::mcp_edges::EdgesToolResult = serde_json::from_value(json!({
        "context": {"value": "worktree=.", "worktree": "/work/example-project", "branch": "main"},
        "symbols": [{
            "symbol": "rift://symbol/rust/docs_example#beacn",
            "edges": {"in": {"total": 0, "items": []}, "out": {"total": 0, "items": []}},
            "closest": [
                "rift://symbol/rust/docs_example#beacon",
                "rift://symbol/rust/docs_example#data_dir"
            ],
            "page": 1,
            "pages": 1,
        }],
    }))
    .expect("the missing edges answer");
    golden(
        &answer,
        &[
            "rift://symbol/rust/docs_example#beacn does not exist. Closest:",
            "context: worktree=. (main worktree)",
            "",
            "rift://symbol/rust/docs_example#beacon",
            "rift://symbol/rust/docs_example#data_dir",
        ],
    );
}

/// `symbols` and `edges` name the closed file or folder, or the manifest with a syntax error, in
/// place of the closest symbols.
#[test]
fn a_symbol_in_a_closed_place_names_it_in_text() {
    let symbol = "rift://symbol/python/pkg/inner#inner_pkg";
    let context =
        json!({"value": "worktree=.", "worktree": "/work/example-project", "branch": "main"});
    let closed = "cannot be opened: permission denied";
    for (place, reason) in [
        (json!({"kind": "file", "path": "pkg/inner.py"}), closed),
        (json!({"kind": "folder", "path": "pkg"}), closed),
        (
            json!({"kind": "file", "path": "kit/Cargo.toml", "line": 2}),
            "has a syntax error at line 2",
        ),
    ] {
        let named = [&place["kind"], &place["path"]].map(|word| word.as_str().expect("a word"));
        let [kind, path] = named;
        let symbols: rift_protocol::mcp_symbol::SymbolsResult = serde_json::from_value(json!({
            "context": context,
            "symbols": [{"symbol": symbol, "sources": [], "unreadable": place}],
        }))
        .expect("a symbols answer");
        let edges: rift_protocol::mcp_edges::EdgesToolResult = serde_json::from_value(json!({
            "context": context,
            "symbols": [{
                "symbol": symbol,
                "edges": {"in": {"total": 0, "items": []}},
                "unreadable": place,
                "page": 1,
                "pages": 1,
            }],
        }))
        .expect("an edges answer");
        let sentence = format!("{symbol} cannot be read: {kind} {path} {reason}.");
        let expected = [sentence.as_str(), "context: worktree=. (main worktree)"];
        golden(&symbols, &expected);
        golden(&edges, &expected);
    }
}

/// A library symbol without a use names its library, and one with uses lists them and says
/// what is not listed.
#[test]
fn a_library_symbol_in_edges_names_its_library_or_its_uses_in_text() {
    let answer = |entry: serde_json::Value| -> rift_protocol::mcp_edges::EdgesToolResult {
        serde_json::from_value(json!({
            "context": {"value": "worktree=.", "worktree": "/work/example-project", "branch": "main"},
            "symbols": [entry],
        }))
        .expect("an edges answer")
    };
    let address = "rift://symbol/python/json#dumps";
    golden(
        &answer(json!({
            "symbol": address,
            "edges": {"in": {"total": 0, "items": []}, "out": {"total": 0, "items": []}},
            "library": {"name": "cpython", "version": "3.12\n3"},
            "page": 1,
            "pages": 1,
        })),
        &[
            "rift://symbol/python/json#dumps belongs to the standard library, cpython 3.12\\n3.",
            "context: worktree=. (main worktree)",
            "",
            "Rift does not read that library here, so it cannot check whether the symbol exists.",
        ],
    );
    golden(
        &answer(json!({
            "symbol": address,
            "edges": {
                "in": {"total": 1, "items": [{
                    "kind": "calls",
                    "symbol": "rift://symbol/python/app#load",
                    "path": "app.py",
                    "line": 4,
                    "at": [{
                        "source": "rift://source?namespace=local&path=app.py#45-61",
                        "line": 5,
                        "derivation": "syntax",
                    }],
                }]},
                "out": {"total": 0, "items": []},
            },
            "undeclared": true,
            "page": 1,
            "pages": 1,
        })),
        &[
            "rift://symbol/python/json#dumps",
            "context: worktree=. (main worktree)",
            "",
            "The project uses this symbol, and Rift finds no declaration of it there. Only uses \
             that Rift's own analysis finds, or that a language engine found before, are listed, \
             and no edge that leaves it.",
            "edges:",
            "  in 1/1:",
            "    calls | rift://symbol/python/app#load | app.py:4 | at app.py:5",
        ],
    );
    golden(
        &answer(json!({
            "symbol": "rift://symbol/rust/anyhow#Result",
            "edges": {
                "in": {"total": 1, "items": [{
                    "kind": "has_type",
                    "symbol": "rift://symbol/rust/app#load",
                    "path": "src/lib.rs",
                    "line": 4,
                    "at": [{
                        "source": "rift://source?namespace=local&path=src/lib.rs#45-61",
                        "line": 4,
                        "derivation": "syntax",
                    }],
                }]},
            },
            "library": {"name": "anyhow", "version": "1.0.105"},
            "undeclared": true,
            "page": 1,
            "pages": 1,
        })),
        &[
            "rift://symbol/rust/anyhow#Result belongs to anyhow 1.0.105.",
            "context: worktree=. (main worktree)",
            "",
            "Rift cannot read its declaration now. Only uses that Rift's own analysis finds, or \
             that a language engine found before, are listed, and no edge that leaves it.",
            "edges:",
            "  in 1/1:",
            "    has_type | rift://symbol/rust/app#load | src/lib.rs:4 | at src/lib.rs:4",
        ],
    );
}

#[test]
fn a_long_missing_address_is_shown_in_part_and_the_closest_one_whole() {
    use rift_protocol::{identity::SymbolAddress, symbol_read::SymbolCandidatesResult};
    let closest = format!("rift://symbol/rust/docs_example#{}", "a".repeat(300));
    let missing = format!("{closest}n");
    let sentence = format!("{}... does not exist. Closest:", &missing[..200]);
    let expected = [
        sentence.as_str(),
        "context: worktree=. (main worktree)",
        "",
        closest.as_str(),
    ];
    let address = |text: &str| SymbolAddress::parse(text).expect("public address");
    let symbols = presented(rift_protocol::mcp_symbol::SymbolCandidateReads {
        context: Some(answer_context("worktree=.")),
        revision: tree_revision(),
        symbols: vec![SymbolCandidatesResult {
            fqdn: address(&missing),
            candidates: Vec::new(),
            pagination: Pagination::new(1, 10, 0),
            undeclared: false,
            library: None,
            unreadable: None,
            closest: vec![address(&closest)],
        }],
        warnings: Vec::new(),
    });
    golden(&symbols, &expected);
    let edges: rift_protocol::mcp_edges::EdgesToolResult = serde_json::from_value(json!({
        "context": {"value": "worktree=.", "worktree": "/work/example-project", "branch": "main"},
        "symbols": [{
            "symbol": missing,
            "edges": {"in": {"total": 0, "items": []}, "out": {"total": 0, "items": []}},
            "closest": [closest],
            "page": 1,
            "pages": 1,
        }],
    }))
    .expect("the missing edges answer");
    golden(&edges, &expected);
}

#[test]
fn a_standard_library_symbol_names_its_library_in_text() {
    use rift_protocol::{identity::SymbolAddress, symbol_read::SymbolCandidatesResult};
    let fqdn = SymbolAddress::parse("rift://symbol/rust/core/result#Result").expect("address");
    let answer = presented(rift_protocol::mcp_symbol::SymbolCandidateReads {
        context: Some(answer_context("worktree=.")),
        revision: tree_revision(),
        symbols: vec![SymbolCandidatesResult {
            fqdn,
            candidates: Vec::new(),
            pagination: Pagination::new(1, 10, 0),
            undeclared: false,
            library: Some(rift_protocol::symbol_read::SymbolLibrary {
                name: "rust".to_owned(),
                version: Some("1.98.0".to_owned()),
            }),
            unreadable: None,
            closest: Vec::new(),
        }],
        warnings: Vec::new(),
    });
    golden(
        &answer,
        &[
            "rift://symbol/rust/core/result#Result belongs to the standard library, rust 1.98.0.",
            "context: worktree=. (main worktree)",
            "",
            "Rift does not read that library here, so it cannot check whether the symbol exists.",
        ],
    );
}

#[test]
fn a_long_library_address_is_shown_in_part() {
    let missing = format!("rift://symbol/python/json#{}", "a".repeat(300));
    let edges: rift_protocol::mcp_edges::EdgesToolResult = serde_json::from_value(json!({
        "context": {"value": "worktree=.", "worktree": "/work/example-project", "branch": "main"},
        "symbols": [{
            "symbol": missing,
            "edges": {"in": {"total": 0, "items": []}, "out": {"total": 0, "items": []}},
            "library": {"name": "cpython", "version": "3.12"},
            "page": 1,
            "pages": 1,
        }],
    }))
    .expect("the edges answer");
    golden(
        &edges,
        &[
            &format!(
                "{}... belongs to the standard library, cpython 3.12.",
                &missing[..200]
            ),
            "context: worktree=. (main worktree)",
            "",
            "Rift does not read that library here, so it cannot check whether the symbol exists.",
        ],
    );
}

fn unavailable_search(
    reason: rift_protocol::symbol_read::SymbolUnavailableReason,
    warnings: Vec<ReadWarning>,
) -> rift_protocol::search_read::SearchUnavailable {
    rift_protocol::search_read::SearchUnavailable::Unavailable {
        reason,
        view: None,
        warnings,
    }
}

#[test]
fn a_symbol_read_renders_candidates_with_operator_diagnostics() {
    let mut answer = presented(rift_protocol::mcp_symbol::SymbolCandidateReads {
        context: None,
        revision: tree_revision(),
        symbols: vec![candidate_example(
            "rift://source?namespace=local&path=a.rs#0-9",
        )],
        warnings: vec![ReadWarning::GlobalAccessDisabled],
    });
    answer.log_warnings();
    assert!(rendered(&answer).contains("doc: A source."));
}

#[test]
fn a_search_renders_no_results_found() {
    use rift_protocol::symbol_read::SymbolUnavailableReason;
    let reason = SymbolUnavailableReason::NoResultsFound;
    let mut unavailable = unavailable_search(
        reason,
        vec![ReadWarning::DocumentationUnavailable {
            detail: "Documentation exceeds the limit.".to_owned(),
        }],
    );
    unavailable.log_warnings();
    let text = rendered(&unavailable);
    assert_eq!(text, "unavailable | no_results_found\n");
}

#[test]
fn a_query_renders_no_results_found_with_operator_diagnostics() {
    use rift_protocol::query::QueryReadResult;
    use rift_protocol::symbol_read::SymbolUnavailableReason;
    let reason = SymbolUnavailableReason::NoResultsFound;
    let warnings = vec![ReadWarning::DocumentationUnavailable {
        detail: "Documentation exceeds the limit.".to_owned(),
    }];
    let answer = QueryReadResult::Unavailable(unavailable_search(reason, warnings));
    let mut output = super::QueryOutput::from(answer);
    output.log_warnings();
    let text = rendered(&output);
    let expected = "unavailable | no_results_found\n";
    assert_eq!(text, expected);
}

#[test]
fn a_read_renders_no_results_found_with_a_global_diagnostic() {
    use rift_protocol::symbol_read::SymbolUnavailableReason;
    let reason = SymbolUnavailableReason::NoResultsFound;
    let mut unavailable = unavailable_search(reason, vec![ReadWarning::GlobalAccessDisabled]);
    unavailable.log_warnings();
    assert_eq!(rendered(&unavailable), "unavailable | no_results_found\n");
}

fn tree_revision() -> rift_protocol::revision::Revision {
    rift_protocol::revision::Revision::tree("0000000000000000.1").expect("tree revision")
}

/// A walked flows answer from `load_default_config` to `parse_config` over `flows`, read in
/// the live files of the main worktree.
fn walked_flows(
    flows: Vec<rift_protocol::mcp_flows::CandidateFlow>,
) -> rift_protocol::mcp_flows::FlowsToolResult {
    use rift_protocol::mcp_flows::{FlowEndpoint, FlowsToolResult};

    FlowsToolResult::Flows {
        context: Some(answer_context("worktree=.")),
        total: Some(flows.len() as u64),
        several_targets: Vec::new(),
        page: 1,
        pages: Some(u64::from(!flows.is_empty())),
        from: FlowEndpoint::Symbol(config_address("load_default_config")),
        to: FlowEndpoint::Symbol(config_address("parse_config")),
        flows,
        warnings: Vec::new(),
    }
}

fn config_address(name: &str) -> rift_protocol::identity::SymbolAddress {
    rift_protocol::identity::SymbolAddress::parse(&format!(
        "rift://symbol/rust/example_project/config#{name}"
    ))
    .expect("a symbol address")
}

/// A step at `name` in `src/config.rs` on `line`, reached over `kind`.
fn config_step(
    name: &str,
    kind: Option<&str>,
    line: Option<u64>,
) -> rift_protocol::mcp_flows::CandidateFlowStep {
    rift_protocol::mcp_flows::CandidateFlowStep {
        symbol: config_address(name),
        kind: kind.map(|kind| rift_protocol::read::ExactKind(kind.to_owned())),
        source: None,
        binding: None,
        path: Some(rift_protocol::read::ProjectPath("src/config.rs".to_owned())),
        line,
        release: None,
    }
}

/// The text of the mock: the title, the context line, an empty line, then one step per line.
#[test]
fn a_flow_names_each_step_with_its_kind_and_place() {
    use rift_protocol::mcp_flows::CandidateFlow;

    let answer = walked_flows(vec![CandidateFlow {
        steps: vec![
            config_step("load_default_config", None, Some(17)),
            config_step("load_config", Some("calls"), Some(11)),
            config_step("parse_config", Some("calls"), Some(21)),
        ],
    }]);
    golden(
        &answer,
        &[
            "flow 1 (2 hops):",
            "context: worktree=. (main worktree)",
            "",
            "rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17",
            "↳ calls | rift://symbol/rust/example_project/config#load_config  | src/config.rs:11",
            "↳ calls | rift://symbol/rust/example_project/config#parse_config | src/config.rs:21",
        ],
    );
}

#[test]
fn a_flow_shows_the_hidden_characters_of_a_path_as_escapes() {
    use rift_protocol::{mcp_flows::CandidateFlow, read::ProjectPath};

    let mut steps = vec![
        config_step("load_config", None, Some(11)),
        config_step("parse_config", Some("calls"), Some(21)),
    ];
    for step in &mut steps {
        step.path = Some(ProjectPath("src/\u{202e}config.rs".to_owned()));
    }
    golden(
        &walked_flows(vec![CandidateFlow { steps }]),
        &[
            "flow 1 (1 hop):",
            "context: worktree=. (main worktree)",
            "",
            "rift://symbol/rust/example_project/config#load_config | src/\\u{202e}config.rs:11",
            "↳ calls | rift://symbol/rust/example_project/config#parse_config | src/\\u{202e}config.rs:21",
        ],
    );
}

#[test]
fn a_page_of_flows_without_a_count_names_the_next_page() {
    use rift_protocol::mcp_flows::{CandidateFlow, FlowsToolResult};

    let mut answer = walked_flows(vec![CandidateFlow {
        steps: vec![
            config_step("load_default_config", None, Some(17)),
            config_step("parse_config", Some("calls"), Some(21)),
        ],
    }]);
    let FlowsToolResult::Flows { total, pages, .. } = &mut answer else {
        panic!("a walked answer");
    };
    (*total, *pages) = (None, None);
    golden(
        &answer,
        &[
            "flow 1 (1 hop):",
            "context: worktree=. (main worktree)",
            "",
            "rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17",
            "↳ calls | rift://symbol/rust/example_project/config#parse_config | src/config.rs:21",
            "next page 2",
        ],
    );
}

#[test]
fn a_flow_aligns_its_hops_around_a_standard_library_hop() {
    use rift_protocol::mcp_flows::CandidateFlow;

    let mut std_step = config_step("read_to_string", Some("calls"), Some(382));
    std_step.symbol =
        rift_protocol::read::SymbolAddress::parse("rift://symbol/rust/std/fs#read_to_string")
            .expect("address");
    std_step.path = Some(rift_protocol::read::ProjectPath("std/src/fs.rs".to_owned()));
    let answer = walked_flows(vec![CandidateFlow {
        steps: vec![
            config_step("load_default_config", None, Some(17)),
            config_step("load_config", Some("calls"), Some(11)),
            std_step,
        ],
    }]);
    golden(
        &answer,
        &[
            "flow 1 (2 hops):",
            "context: worktree=. (main worktree)",
            "",
            "rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17",
            "↳ calls | rift://symbol/rust/example_project/config#load_config | src/config.rs:11",
            "↳ calls | rift://symbol/rust/std/fs#read_to_string              | std/src/fs.rs:382",
        ],
    );
}

#[test]
fn two_flows_each_carry_their_context_a_blank_line_between_them() {
    use rift_protocol::mcp_flows::CandidateFlow;

    let mut outside = config_step("parse_config", Some("calls"), None);
    outside.path = None;
    let answer = walked_flows(vec![
        CandidateFlow {
            steps: vec![config_step("load_default_config", None, Some(17)), outside],
        },
        CandidateFlow {
            steps: vec![
                config_step("load_default_config", None, Some(17)),
                config_step("load_config", Some("references"), None),
                config_step("parse_config", None, Some(21)),
            ],
        },
    ]);
    golden(
        &answer,
        &[
            "flow 1 (1 hop):",
            "context: worktree=. (main worktree)",
            "",
            "rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17",
            "↳ calls | rift://symbol/rust/example_project/config#parse_config",
            "",
            "flow 2 (2 hops):",
            "context: worktree=. (main worktree)",
            "",
            "rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17",
            "↳ references | rift://symbol/rust/example_project/config#load_config  | src/config.rs",
            "↳ edge       | rift://symbol/rust/example_project/config#parse_config | src/config.rs:21",
        ],
    );
}

/// A flows answer from `parse_config` to `load_default_config` whose walk found no flow.
fn no_flow_answer(
    several_targets: Vec<rift_protocol::mcp_flows::SeveralTargets>,
) -> rift_protocol::mcp_flows::FlowsToolResult {
    use rift_protocol::mcp_flows::{FlowEndpoint, FlowsToolResult};

    FlowsToolResult::Flows {
        context: Some(answer_context("worktree=.")),
        from: FlowEndpoint::Symbol(config_address("parse_config")),
        to: FlowEndpoint::Symbol(config_address("load_default_config")),
        flows: Vec::new(),
        total: Some(0),
        page: 1,
        pages: Some(0),
        several_targets,
        warnings: Vec::new(),
    }
}

#[test]
fn no_flow_names_the_requested_pair_and_its_context() {
    golden(
        &no_flow_answer(Vec::new()),
        &[
            "no flow from rift://symbol/rust/example_project/config#parse_config \
             to rift://symbol/rust/example_project/config#load_default_config",
            "context: worktree=. (main worktree)",
        ],
    );
}

#[test]
fn a_page_past_the_last_flow_names_the_page_and_the_total() {
    use rift_protocol::mcp_flows::FlowsToolResult;

    let page_of = |listed: u64, count: u64| {
        let mut answer = no_flow_answer(Vec::new());
        if let FlowsToolResult::Flows {
            total, page, pages, ..
        } = &mut answer
        {
            *total = Some(listed);
            *page = 9;
            *pages = Some(count);
        }
        answer
    };
    let context = "context: worktree=. (main worktree)";
    golden(
        &page_of(3, 1),
        &[
            "0 flows of 3 from rift://symbol/rust/example_project/config#parse_config \
             to rift://symbol/rust/example_project/config#load_default_config | page 9/1",
            context,
        ],
    );
    golden(
        &page_of(0, 2),
        &[
            "no flow from rift://symbol/rust/example_project/config#parse_config \
             to rift://symbol/rust/example_project/config#load_default_config | page 9/2",
            context,
        ],
    );
}

#[test]
fn no_flow_names_each_caller_whose_calls_have_several_targets() {
    use rift_protocol::mcp_flows::SeveralTargets;

    let several = vec![
        SeveralTargets {
            symbol: config_address("load_config"),
            calls: 1,
        },
        SeveralTargets {
            symbol: config_address("parse_config"),
            calls: 2,
        },
    ];
    golden(
        &no_flow_answer(several),
        &[
            "no flow from rift://symbol/rust/example_project/config#parse_config \
             to rift://symbol/rust/example_project/config#load_default_config",
            "context: worktree=. (main worktree)",
            "",
            "1 call in rift://symbol/rust/example_project/config#load_config has several \
             possible targets. Read its edges to see them.",
            "2 calls in rift://symbol/rust/example_project/config#parse_config have several \
             possible targets. Read its edges to see them.",
        ],
    );
}

#[test]
fn no_flow_names_the_next_page_of_callers() {
    use rift_protocol::mcp_flows::{FlowsToolResult, SeveralTargets};

    let mut answer = no_flow_answer(vec![SeveralTargets {
        symbol: config_address("load_config"),
        calls: 1,
    }]);
    if let FlowsToolResult::Flows { pages, .. } = &mut answer {
        *pages = Some(2);
    }
    golden(
        &answer,
        &[
            "no flow from rift://symbol/rust/example_project/config#parse_config \
             to rift://symbol/rust/example_project/config#load_default_config",
            "context: worktree=. (main worktree)",
            "",
            "1 call in rift://symbol/rust/example_project/config#load_config has several \
             possible targets. Read its edges to see them.",
            "next page 2",
        ],
    );
}

#[test]
fn a_failed_flow_read_names_the_pair_and_its_reason() {
    use rift_protocol::mcp_flows::{FlowEndpoint, FlowsToolResult};
    use rift_protocol::symbol_read::SymbolUnavailableReason;

    golden(
        &FlowsToolResult::Unavailable {
            context: Some(answer_context("worktree=.")),
            from: FlowEndpoint::Symbol(config_address("parse_config")),
            to: FlowEndpoint::Symbol(config_address("load_default_config")),
            reason: SymbolUnavailableReason::Selection,
            warnings: Vec::new(),
        },
        &[
            "flows from rift://symbol/rust/example_project/config#parse_config \
             to rift://symbol/rust/example_project/config#load_default_config",
            "context: worktree=. (main worktree)",
            "",
            "unavailable | Selection",
        ],
    );
}

#[test]
fn syntax_allocation_fixture_keeps_every_element_and_source() {
    let fixture = syntax_fixture();
    let answer = syntax_query(&fixture);
    let text = rendered(&answer);
    let structured = serde_json::to_value(&answer).expect("syntax output JSON");
    let declaration = &fixture.declarations[0];
    for element in fixture.read.syntax.iter().flatten() {
        assert!(
            text.contains(&element.kind.0),
            "syntax kind remains measured"
        );
        let start = usize::try_from(element.range.start - declaration.span.range.start)
            .expect("element start");
        let end =
            usize::try_from(element.range.end - declaration.span.range.start).expect("element end");
        assert!(
            structured["answer"]["bindings"]
                .as_array()
                .expect("syntax rows")
                .iter()
                .any(|row| row["source"]["value"] == declaration.text[start..end])
        );
    }
}

#[test]
fn empty_documentation_keeps_the_symbol_and_its_source() {
    let mut candidate = candidate_example("rift://source?namespace=local&path=a.rs#0-9");
    for source in candidate
        .candidates
        .iter_mut()
        .flat_map(|candidate| &mut candidate.sources)
    {
        source.documentation.clear();
    }
    let text = rendered(&presented_one(candidate));
    assert!(text.contains("path=a.rs#0-9 :"), "{text}");
    assert!(text.contains("rift://symbol/rust/app/a#A"), "{text}");
}

/// An answer context with the value `value` in the main or the agent-a worktree.
fn answer_context(value: &str) -> rift_protocol::context::AnswerContext {
    let value = rift_protocol::context::ReadContext::parse(value).expect("a context value");
    let worktree = if value.reads_main_worktree() {
        "/work/example-project"
    } else {
        "/work/example-project/.claude/worktrees/agent-a"
    };
    rift_protocol::context::AnswerContext {
        value,
        worktree: worktree.to_owned(),
        branch: None,
        head: None,
        reference: None,
        commit: None,
    }
}

/// The five tabs of the mocks context line: the requested context, the address an element
/// starts with, and the context line under it.
const CONTEXT_TABS: [(&str, &str, &str); 5] = [
    (
        "worktree=.",
        "rift://symbol/rust/example_project/config#load_config",
        "context: worktree=. (main worktree)",
    ),
    (
        "worktree=agent-a",
        "rift://symbol/rust/example_project/config#load_config",
        "context: worktree=agent-a",
    ),
    (
        "revision=main",
        "rift://symbol/rust/example_project/config#load_config",
        "context: worktree=.&revision=main (main worktree)",
    ),
    (
        "worktree=agent-a&revision=HEAD~1",
        "rift://symbol/rust/example_project/config#load_config",
        "context: worktree=agent-a&revision=HEAD~1",
    ),
    (
        "package=pkg:cargo/serde@1.0.228",
        "rift://symbol/rust/serde#Serialize",
        "context: worktree=.&package=pkg:cargo/serde@1.0.228 (main worktree)",
    ),
];

/// Asserts that `text` starts with the element head `head`, the context line `line` and one
/// empty line, and that the content after them starts at the left margin.
fn assert_element_head(tool: &str, text: &str, head: &str, line: &str) {
    let prefix = format!("{head}\n{line}\n\n");
    assert!(text.starts_with(&prefix), "{tool}: {text}");
    let content = &text[prefix.len()..];
    assert!(
        !content.is_empty() && !content.starts_with(char::is_whitespace),
        "{tool}: content from the left margin: {text}"
    );
}

#[test]
fn every_tool_writes_the_context_line_of_the_mocks_tabs() {
    use rift_protocol::mcp_flows::{CandidateFlow, CandidateFlowStep};
    use rift_protocol::query::{QueryAnswer, QueryReadResult, QueryResult};
    use rift_protocol::read::ExactKind;

    for (value, head, line) in CONTEXT_TABS {
        let context = answer_context(value);
        assert_eq!(
            rift_protocol::context::ReadContext::parse(line).expect("the line parses"),
            context.value,
            "{line}"
        );

        let mut symbols: rift_protocol::mcp_symbol::SymbolsResult = serde_json::from_value(json!({
            "symbols": [{"symbol": head, "sources": [], "page": 1, "pages": 1}],
        }))
        .expect("a symbols answer");
        symbols.context = Some(context.clone());
        let symbol_text = rendered(&symbols);
        assert_element_head("symbols", &symbol_text, head, line);
        assert_eq!(symbol_text, format!("{head}\n{line}\n\nsources (1/1):\n"));

        let mut edges: rift_protocol::mcp_edges::EdgesToolResult = serde_json::from_value(json!({
            "symbols": [{"symbol": head, "edges": {}, "page": 1, "pages": 1}],
        }))
        .expect("an edges answer");
        edges.context = Some(context.clone());
        assert_element_head("edges", &rendered(&edges), head, line);

        let step = |name: &str, kind: Option<&str>| CandidateFlowStep {
            symbol: config_address(name),
            kind: kind.map(|kind| ExactKind(kind.to_owned())),
            source: None,
            binding: None,
            path: None,
            line: None,
            release: None,
        };
        let mut flows = walked_flows(vec![CandidateFlow {
            steps: vec![
                step("load_default_config", None),
                step("parse_config", Some("calls")),
            ],
        }]);
        *flows.context_mut() = Some(context.clone());
        let flow_text = rendered(&flows);
        assert_element_head("flows", &flow_text, "flow 1 (1 hop):", line);
        assert_eq!(
            flow_text,
            text(&[
                "flow 1 (1 hop):",
                line,
                "",
                "rift://symbol/rust/example_project/config#load_default_config",
                "↳ calls | rift://symbol/rust/example_project/config#parse_config",
            ])
        );
        let mut empty = walked_flows(Vec::new());
        *empty.context_mut() = Some(context.clone());
        let no_flow = "no flow from rift://symbol/rust/example_project/config#load_default_config \
                       to rift://symbol/rust/example_project/config#parse_config";
        assert_eq!(rendered(&empty), format!("{no_flow}\n{line}\n"));

        let search: crate::output::QueryOutput = QueryReadResult::Results(Box::new(QueryResult {
            contexts: Vec::new(),
            context: Some(context.clone()),
            answer: QueryAnswer::Boolean { value: true },
            view: None,
            pagination: None,
            revision: None,
            warnings: Vec::new(),
        }))
        .into();
        assert_element_head("search", &rendered(&search), "row 1 | page 1/1", line);
        let json = serde_json::to_value(&search).expect("search JSON");
        assert_eq!(
            json["context"],
            serde_json::to_value(&context).expect("context JSON")
        );
    }
}

#[test]
fn a_change_answer_names_both_states_under_its_title() {
    let answer = rift_protocol::change::ChangeResult {
        warnings: Vec::new(),
        from: Some(answer_context("revision=HEAD")),
        to: Some(answer_context("worktree=.")),
        changes: Vec::new(),
        pagination: rift_protocol::read::Pagination {
            page: 1,
            pages: 0,
            max_results: 10,
            total: 0,
        },
    };

    let text = super::text_of(&rift_protocol::change::ChangeToolResult::from(answer))
        .expect("change text");

    assert_eq!(
        text,
        "0 changes\nfrom: worktree=.&revision=HEAD (main worktree)\nto: worktree=. (main worktree)\n\n"
    );
}

/// A change side of `path` at `line` read through `query`, under the public address `symbol`.
fn change_side(
    symbol: &str,
    query: &str,
    path: &str,
    range: &str,
    line: u64,
) -> rift_protocol::change::ChangeIdentity {
    rift_protocol::change::ChangeIdentity {
        fqdn: Some(rift_protocol::identity::SymbolAddress::parse(symbol).expect("public address")),
        source: serde_json::from_value(json!(format!(
            "rift://source?namespace=local{query}&path={path}#{range}"
        )))
        .expect("source address"),
        line: Some(line),
        binding: None,
    }
}

fn change_answer(
    changes: Vec<rift_protocol::change::ContributionChange>,
    pagination: rift_protocol::read::Pagination,
) -> rift_protocol::change::ChangeResult {
    rift_protocol::change::ChangeResult {
        warnings: Vec::new(),
        from: Some(answer_context("revision=HEAD")),
        to: Some(answer_context("worktree=.")),
        changes,
        pagination,
    }
}

#[test]
fn change_keeps_the_manifest_path_and_line_in_both_answers() {
    use rift_protocol::{
        change::ChangeToolResult,
        read::{Pagination, ReadWarning},
    };
    let mut result = change_answer(
        vec![],
        Pagination {
            page: 1,
            pages: 0,
            max_results: 10,
            total: 0,
        },
    );
    result.warnings.push(ReadWarning::ManifestSyntax {
        path: "kit/Cargo.toml".into(),
        line: 3,
    });
    let mut answer = ChangeToolResult::from(result);
    super::record_warnings(&mut answer.warnings);
    assert_eq!(json!(answer)["warnings"][0]["line"], 3);
    assert!(
        super::text_of(&answer)
            .expect("text")
            .contains("kit/Cargo.toml has a syntax error at line 3")
    );
}

#[test]
fn a_change_answer_lists_modified_added_and_removed_in_aligned_columns() {
    use rift_protocol::change::{ChangeKind, ContributionChange};
    let config = "rift://symbol/rust/example_project/config";
    let revision = "&revision=038ba410ffc77064f73241cbb1101cada0c8dd6f";
    let answer = change_answer(
        vec![
            ContributionChange {
                submodule: None,
                unreadable_file: None,
                unreadable_folder: None,
                kind: ChangeKind::Modified,
                before: Some(change_side(
                    &format!("{config}#load_config"),
                    revision,
                    "src/config.rs",
                    "171-314",
                    9,
                )),
                after: Some(change_side(
                    &format!("{config}#load_config"),
                    "",
                    "src/config.rs",
                    "218-361",
                    11,
                )),
            },
            ContributionChange {
                submodule: None,
                unreadable_file: None,
                unreadable_folder: None,
                kind: ChangeKind::Added,
                before: None,
                after: Some(change_side(
                    &format!("{config}#load_default_config"),
                    "",
                    "src/config.rs",
                    "412-515",
                    17,
                )),
            },
            ContributionChange {
                submodule: None,
                unreadable_file: None,
                unreadable_folder: None,
                kind: ChangeKind::Removed,
                before: Some(change_side(
                    &format!("{config}#old"),
                    revision,
                    "src/legacy/config.rs",
                    "0-40",
                    120,
                )),
                after: None,
            },
        ],
        rift_protocol::read::Pagination {
            page: 1,
            pages: 1,
            max_results: 10,
            total: 3,
        },
    );

    let text = super::text_of(&rift_protocol::change::ChangeToolResult::from(answer))
        .expect("change text");

    assert_eq!(
        text,
        concat!(
            "changes 1-3 of 3 | page 1/1\n",
            "from: worktree=.&revision=HEAD (main worktree)\n",
            "to: worktree=. (main worktree)\n",
            "\n",
            "modified | rift://symbol/rust/example_project/config#load_config\n",
            "  before src/config.rs:9          | rift://source?namespace=local&revision=038ba410ffc77064f73241cbb1101cada0c8dd6f&path=src/config.rs#171-314\n",
            "  after  src/config.rs:11         | rift://source?namespace=local&path=src/config.rs#218-361\n",
            "added    | rift://symbol/rust/example_project/config#load_default_config\n",
            "  after  src/config.rs:17         | rift://source?namespace=local&path=src/config.rs#412-515\n",
            "removed  | rift://symbol/rust/example_project/config#old\n",
            "  before src/legacy/config.rs:120 | rift://source?namespace=local&revision=038ba410ffc77064f73241cbb1101cada0c8dd6f&path=src/legacy/config.rs#0-40\n",
        )
    );
}

#[test]
fn a_changed_submodule_is_named_by_its_folder_and_both_commits() {
    use rift_protocol::change::{ChangeKind, ContributionChange, SubmoduleChange};
    let answer = change_answer(
        vec![ContributionChange {
            submodule: Some(SubmoduleChange {
                path: "vendored/lib".to_owned(),
                before: Some("1111111111111111111111111111111111111111".to_owned()),
                after: Some("2222222222222222222222222222222222222222".to_owned()),
                edited_files: true,
            }),
            unreadable_file: None,
            unreadable_folder: None,
            kind: ChangeKind::Modified,
            before: None,
            after: None,
        }],
        rift_protocol::read::Pagination {
            page: 1,
            pages: 1,
            max_results: 10,
            total: 1,
        },
    );

    let text = super::text_of(&rift_protocol::change::ChangeToolResult::from(answer))
        .expect("change text");

    let rows = concat!(
        "modified | submodule vendored/lib | edited files\n",
        "  before vendored/lib | commit 1111111111111111111111111111111111111111\n",
        "  after  vendored/lib | commit 2222222222222222222222222222222222222222\n",
    );
    assert!(text.ends_with(rows), "{text}");
}

#[test]
fn a_changed_file_is_named_by_its_path() {
    use rift_protocol::change::{ChangeIdentity, ChangeKind, ContributionChange};
    let side = |revision: &str| ChangeIdentity {
        fqdn: None,
        source: serde_json::from_value(json!(format!(
            "rift://source?namespace=local{revision}&path=go.mod"
        )))
        .expect("source address"),
        line: None,
        binding: None,
    };
    let answer = change_answer(
        vec![ContributionChange {
            submodule: None,
            unreadable_file: None,
            unreadable_folder: None,
            kind: ChangeKind::Modified,
            before: Some(side("&revision=main")),
            after: Some(side("")),
        }],
        rift_protocol::read::Pagination {
            page: 1,
            pages: 1,
            max_results: 10,
            total: 1,
        },
    );

    let text = super::text_of(&rift_protocol::change::ChangeToolResult::from(answer))
        .expect("change text");

    let rows = concat!(
        "modified | file go.mod\n",
        "  before go.mod | rift://source?namespace=local&revision=main&path=go.mod\n",
        "  after  go.mod | rift://source?namespace=local&path=go.mod\n",
    );
    assert!(text.ends_with(rows), "{text}");
}

#[test]
fn a_file_or_folder_that_cannot_be_read_is_named_by_its_path() {
    use rift_protocol::change::{ChangeKind, ContributionChange};
    let unreadable = |file: Option<&str>, folder: Option<&str>| ContributionChange {
        submodule: None,
        unreadable_file: file.map(str::to_owned),
        unreadable_folder: folder.map(str::to_owned),
        kind: ChangeKind::Unreadable,
        before: None,
        after: None,
    };
    let answer = change_answer(
        vec![
            unreadable(None, Some("src/closed")),
            unreadable(Some("src/other.py"), None),
        ],
        rift_protocol::read::Pagination {
            page: 1,
            pages: 1,
            max_results: 10,
            total: 2,
        },
    );

    let text = super::text_of(&rift_protocol::change::ChangeToolResult::from(answer))
        .expect("change text");

    let rows = concat!(
        "unreadable | folder src/closed | cannot be read\n",
        "unreadable | file src/other.py | cannot be read\n",
    );
    assert!(text.ends_with(rows), "{text}");
}

#[test]
fn a_change_answer_past_its_last_page_names_the_page_and_the_total() {
    let answer = change_answer(
        Vec::new(),
        rift_protocol::read::Pagination {
            page: 3,
            pages: 1,
            max_results: 10,
            total: 2,
        },
    );

    let text = super::text_of(&rift_protocol::change::ChangeToolResult::from(answer))
        .expect("change text");

    assert_eq!(
        text.lines().next(),
        Some("0 changes of 2 | page 3/1"),
        "{text}"
    );
}

#[test]
fn a_flow_in_a_linked_worktree_names_it_without_the_main_worktree_note() {
    let mut answer = walked_flows(vec![rift_protocol::mcp_flows::CandidateFlow {
        steps: vec![
            config_step("load_default_config", None, Some(17)),
            config_step("parse_config", Some("calls"), Some(21)),
        ],
    }]);
    *answer.context_mut() = Some(answer_context("worktree=agent-a&revision=HEAD~1"));
    let text = rendered(&answer);
    assert!(
        text.lines().nth(1) == Some("context: worktree=agent-a&revision=HEAD~1"),
        "{text}"
    );
}

/// The `symbols` answer of the wire value `symbols` read in the main worktree.
fn symbols_wire(symbols: &serde_json::Value) -> rift_protocol::mcp_symbol::SymbolsResult {
    serde_json::from_value(json!({
        "context": {"value": "worktree=.", "worktree": "/work/example-project"},
        "symbols": symbols,
    }))
    .expect("symbols answer")
}

#[test]
fn symbols_text_of_a_rust_function_has_doc_edges_and_preview() {
    let address = "rift://symbol/rust/example_project/config";
    let edge = |kind: &str, symbol: &str, place: Option<(&str, u64)>| {
        let mut edge = json!({"kind": kind, "symbol": symbol});
        if let Some((path, line)) = place {
            edge["path"] = json!(path);
            edge["line"] = json!(line);
        }
        edge
    };
    let answer = symbols_wire(&json!([{
        "symbol": format!("{address}#load_config"),
        "name": "load_config",
        "sources": [{
            "source": "rift://source?namespace=local&path=src/config.rs#218-361",
            "path": "src/config.rs", "line": 11, "kind": "function", "visibility": "pub",
            "documentation": "Loads the workspace configuration from `rift.toml`.",
            "edges": {
                "in": {"total": 2, "items": [
                    edge("calls", &format!("{address}#load_default_config"), Some(("src/config.rs", 17))),
                    edge("contains", address, Some(("src/lib.rs", 1))),
                ]},
                "out": {"total": 6, "items": [
                    edge("calls", &format!("{address}#parse_config"), Some(("src/config.rs", 21))),
                    edge("calls", "rift://symbol/rust/std/fs#read_to_string", None),
                    edge("has_type", &format!("{address}#Config"), Some(("src/config.rs", 6))),
                    edge("has_type", "rift://symbol/rust/example_project/error#ConfigError", Some(("src/error.rs", 2))),
                    edge("has_type", "rift://symbol/rust/core/result#Result", None),
                ]},
            },
            "preview": "pub fn load_config(path: &Path) -> Result<Config, ConfigError> {\n    let text = std::fs::read_to_string(path)?;\n    parse_config(path, &text)\n}",
            "lines": 4,
        }],
        "page": 1, "pages": 1,
    }]));
    let text = rendered(&answer);
    assert_no_trailing_space(&text);
    assert!(!text.contains('\t'), "{text:?}");
    assert_eq!(
        text,
        "rift://symbol/rust/example_project/config#load_config\ncontext: worktree=. (main worktree)\n\nsources (1/1):\n  rift://source?namespace=local&path=src/config.rs#218-361 :\n    doc: Loads the workspace configuration from `rift.toml`.\n    edges:\n      in 2/2:\n        calls    | rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17\n        contains | rift://symbol/rust/example_project/config                     | src/lib.rs:1\n      out 5/6:\n        calls    | rift://symbol/rust/example_project/config#parse_config        | src/config.rs:21\n        calls    | rift://symbol/rust/std/fs#read_to_string\n        has_type | rift://symbol/rust/example_project/config#Config              | src/config.rs:6\n        has_type | rift://symbol/rust/example_project/error#ConfigError          | src/error.rs:2\n        has_type | rift://symbol/rust/core/result#Result\n    preview:\n      pub fn load_config(path: &Path) -> Result<Config, ConfigError> {\n          let text = std::fs::read_to_string(path)?;\n          parse_config(path, &text)\n      }\n"
    );
}

#[test]
fn symbols_text_of_a_standard_library_function_has_callers_and_inner_function() {
    let function = "rift://symbol/rust/std/fs#read_to_string";
    let edge = |kind: &str, symbol: &str, path: &str, line: u64| json!({"kind": kind, "symbol": symbol, "path": path, "line": line});
    let answer = symbols_wire(&json!([{
        "symbol": function,
        "name": "read_to_string",
        "sources": [{
            "source": "rift://source?namespace=stdlib&runtime=rust&revision=1.98.1&path=std/src/fs.rs#14024-14496",
            "path": "std/src/fs.rs", "line": 382, "kind": "function", "visibility": "pub",
            "documentation": "Reads the entire contents of a file into a string.",
            "edges": {
                "in": {"total": 2, "items": [
                    edge("calls", "rift://symbol/rust/example_project/config#load_config", "src/config.rs", 11),
                    edge("contains", "rift://symbol/rust/std/fs", "std/src/lib.rs", 628),
                ]},
                "out": {"total": 3, "items": [
                    edge("contains", "rift://symbol/rust/std/fs#read_to_string/inner", "std/src/fs.rs", 383),
                    edge("calls", "rift://symbol/rust/std/fs#read_to_string/inner", "std/src/fs.rs", 383),
                    edge("has_type", "rift://symbol/rust/std/path#Path", "std/src/path.rs", 2356),
                ]},
            },
            "preview": "pub fn read_to_string<P: AsRef<Path>>(path: P) -> io::Result<String> {\n    fn inner(path: &Path) -> io::Result<String> {\n        let mut file = File::open(path)?;",
            "lines": 3,
        }],
        "page": 1, "pages": 1,
    }]));
    let text = rendered(&answer);
    assert_no_trailing_space(&text);
    assert!(!text.contains('\t'), "{text:?}");
    assert_eq!(
        text,
        "rift://symbol/rust/std/fs#read_to_string\ncontext: worktree=. (main worktree)\n\nsources (1/1):\n  rift://source?namespace=stdlib&runtime=rust&revision=1.98.1&path=std/src/fs.rs#14024-14496 :\n    doc: Reads the entire contents of a file into a string.\n    edges:\n      in 2/2:\n        calls    | rift://symbol/rust/example_project/config#load_config | src/config.rs:11\n        contains | rift://symbol/rust/std/fs                             | std/src/lib.rs:628\n      out 3/3:\n        contains | rift://symbol/rust/std/fs#read_to_string/inner        | std/src/fs.rs:383\n        calls    | rift://symbol/rust/std/fs#read_to_string/inner        | std/src/fs.rs:383\n        has_type | rift://symbol/rust/std/path#Path                      | std/src/path.rs:2356\n    preview:\n      pub fn read_to_string<P: AsRef<Path>>(path: P) -> io::Result<String> {\n          fn inner(path: &Path) -> io::Result<String> {\n              let mut file = File::open(path)?;\n"
    );
}

#[test]
fn symbols_text_of_a_source_without_edges_goes_on_with_its_preview() {
    let answer = symbols_wire(&json!([{
        "symbol": "rift://symbol/rust/example_project/config#LIMIT",
        "name": "LIMIT",
        "sources": [{
            "source": "rift://source?namespace=local&path=src/config.rs#0-22",
            "path": "src/config.rs", "line": 1, "kind": "constant",
            "edges": {"in": {"total": 0, "items": []}, "out": {"total": 0, "items": []}},
            "preview": "const LIMIT: u32 = 10;", "lines": 1,
        }],
        "page": 1, "pages": 1,
    }]));
    assert_eq!(
        rendered(&answer),
        "rift://symbol/rust/example_project/config#LIMIT\ncontext: worktree=. (main worktree)\n\nsources (1/1):\n  rift://source?namespace=local&path=src/config.rs#0-22 :\n    preview:\n      const LIMIT: u32 = 10;\n"
    );
}

#[test]
fn symbols_text_of_a_source_without_the_outgoing_direction_lists_the_incoming_edges() {
    let answer = symbols_wire(&json!([{
        "symbol": "rift://symbol/rust/std/fs#read_to_string",
        "name": "read_to_string",
        "sources": [{
            "source": "rift://source?namespace=stdlib&runtime=rust&revision=1.98.1&path=std/src/fs.rs#14024-14496",
            "path": "std/src/fs.rs", "line": 382, "kind": "function",
            "edges": {"in": {"total": 1, "items": [{"kind": "calls",
                "symbol": "rift://symbol/rust/example_project/config#load_config",
                "path": "src/config.rs", "line": 11}]}},
        }],
        "page": 1, "pages": 1,
    }]));
    let structured = serde_json::to_value(&answer).expect("answer serializes");
    let edges = &structured["symbols"][0]["sources"][0]["edges"];
    assert!(edges.get("out").is_none(), "{edges}");
    assert_eq!(
        rendered(&answer),
        "rift://symbol/rust/std/fs#read_to_string\ncontext: worktree=. (main worktree)\n\nsources (1/1):\n  rift://source?namespace=stdlib&runtime=rust&revision=1.98.1&path=std/src/fs.rs#14024-14496 :\n    edges:\n      in 1/1:\n        calls | rift://symbol/rust/example_project/config#load_config | src/config.rs:11\n"
    );
}

#[test]
fn symbols_text_of_a_typescript_label_lists_three_sources() {
    let contains = |path: &str| {
        json!({"in": {"total": 1, "items": [{"kind": "contains",
            "symbol": "rift://symbol/typescript/web/label", "path": path, "line": 1}]},
            "out": {"total": 0, "items": []}})
    };
    let source = |range: &str, path: &str, preview: &str| {
        json!({
            "source": format!("rift://source?namespace=local&path={path}#{range}"),
            "path": path, "line": 1, "kind": "constant",
            "edges": contains(path), "preview": preview, "lines": 1,
        })
    };
    let answer = symbols_wire(&json!([{
        "symbol": "rift://symbol/typescript/web/label#Label",
        "name": "Label",
        "sources": [
            source("7-37", "web/label.ts", "type Label = { text: string };"),
            source("51-94", "web/label.ts", "const Label = (text: string) => ({ text });"),
            source("13-43", "web/label.tsx", "const Label = () => <label />;"),
        ],
        "page": 1, "pages": 1,
    }]));
    let text = rendered(&answer);
    assert_no_trailing_space(&text);
    let part = |source: &str, file: &str, code: &str| {
        format!(
            "  rift://source?namespace=local&path={source} :\n    edges:\n      in 1/1:\n        contains | rift://symbol/typescript/web/label | {file}:1\n    preview:\n      {code}\n"
        )
    };
    assert_eq!(
        text,
        format!(
            "rift://symbol/typescript/web/label#Label\ncontext: worktree=. (main worktree)\n\nsources (1/1):\n{}{}{}",
            part(
                "web/label.ts#7-37",
                "web/label.ts",
                "type Label = { text: string };"
            ),
            part(
                "web/label.ts#51-94",
                "web/label.ts",
                "const Label = (text: string) => ({ text });"
            ),
            part(
                "web/label.tsx#13-43",
                "web/label.tsx",
                "const Label = () => <label />;"
            ),
        )
    );
}

#[test]
fn symbols_text_of_a_java_parser_in_two_modules_has_previews_only() {
    let source = |module: &str| {
        json!({
            "source": format!("rift://source?namespace=local&module={module}&path=src/com/acme/util/Parser.java#24-64"),
            "path": "src/com/acme/util/Parser.java", "line": 1, "kind": "class",
            "preview": "public final class Parser { int depth; }", "lines": 1,
        })
    };
    let answer = symbols_wire(&json!([{
        "symbol": "rift://symbol/java/com/acme/util#Parser",
        "name": "Parser",
        "sources": [source("com.acme.reader"), source("com.acme.writer")],
        "page": 1, "pages": 1,
    }]));
    let text = rendered(&answer);
    assert_no_trailing_space(&text);
    assert_eq!(
        text,
        "rift://symbol/java/com/acme/util#Parser\ncontext: worktree=. (main worktree)\n\nsources (1/1):\n  rift://source?namespace=local&module=com.acme.reader&path=src/com/acme/util/Parser.java#24-64 :\n    preview:\n      public final class Parser { int depth; }\n  rift://source?namespace=local&module=com.acme.writer&path=src/com/acme/util/Parser.java#24-64 :\n    preview:\n      public final class Parser { int depth; }\n"
    );
}

fn cells(row: &[Option<&str>]) -> Vec<Option<String>> {
    row.iter().map(|cell| cell.map(str::to_owned)).collect()
}

#[test]
fn aligned_rows_pad_a_missing_cell_and_stop_after_the_last_filled_one() {
    let lines = super::layout::aligned_rows(&[
        cells(&[
            Some("calls"),
            Some("a#b"),
            Some("src/x.rs:1"),
            Some("at y:2"),
        ]),
        cells(&[Some("has_type"), Some("std#Path"), None, Some("at y:3")]),
        cells(&[Some("calls"), Some("a#c"), Some("s:1"), None]),
        cells(&[Some("calls"), Some("a#d"), None, None]),
    ]);
    assert_eq!(
        lines,
        [
            "calls    | a#b      | src/x.rs:1 | at y:2",
            "has_type | std#Path |            | at y:3",
            "calls    | a#c      | s:1",
            "calls    | a#d",
        ]
    );
    assert_no_trailing_space(&lines.join("\n"));
}

#[test]
fn aligned_rows_count_characters_of_a_non_ascii_path() {
    let lines = super::layout::aligned_rows(&[
        cells(&[Some("calls"), Some("src/привет.rs:1"), Some("at a")]),
        cells(&[Some("calls"), Some("src/x.rs:1"), Some("at b")]),
    ]);
    assert_eq!(
        lines,
        [
            "calls | src/привет.rs:1 | at a",
            "calls | src/x.rs:1      | at b",
        ]
    );
}

#[test]
fn aligned_rows_keep_a_path_with_hidden_characters_on_one_line() {
    let lines = super::layout::aligned_rows(&[
        cells(&[Some("calls"), Some("src/a\nb.rs:1"), Some("at a")]),
        cells(&[Some("calls"), Some("src/\u{202e}b.rs:1"), Some("at b")]),
    ]);
    assert_eq!(
        lines,
        [
            "calls | src/a\\nb.rs:1      | at a",
            "calls | src/\\u{202e}b.rs:1 | at b",
        ]
    );
}

#[test]
fn an_address_of_seventy_thousand_characters_pads_the_other_rows_to_the_clamp_alone() {
    let long = "x".repeat(70_000);
    let lines = super::layout::aligned_rows(&[
        cells(&[Some("calls"), Some(&long), Some("p:1")]),
        cells(&[Some("calls"), Some("a#b"), Some("p:2")]),
    ]);
    assert_eq!(lines[0].len(), "calls | ".len() + 70_000 + " | p:1".len());
    assert_eq!(lines[1], format!("calls | {:<200} | p:2", "a#b"));
}

#[test]
fn sources_text_matches_the_mock() {
    let answer: rift_protocol::mcp_sources::SourcesToolResult = serde_json::from_value(json!({
        "context": {"value": "worktree=.", "worktree": "/work/example-project"},
        "sources": [
            {
                "source": "rift://source?namespace=local&path=src/config.rs#218-361",
                "path": "src/config.rs", "first_line": 11, "last_line": 14,
                "text": "pub fn load_config(path: &Path) -> Result<Config, ConfigError> {\n    let text = std::fs::read_to_string(path)?;\n    parse_config(path, &text)\n}",
                "page": 1, "pages": 1,
            },
            {
                "source": "rift://source?namespace=local&path=src/lib.rs",
                "path": "src/lib.rs", "first_line": 1, "last_line": 2,
                "text": "pub mod config;\npub mod error;",
                "page": 1, "pages": 1,
            },
        ],
    }))
    .expect("sources answer");
    assert_eq!(
        rendered(&answer),
        "rift://source?namespace=local&path=src/config.rs#218-361 | lines 11-14 | page 1/1\ncontext: worktree=. (main worktree)\n\npub fn load_config(path: &Path) -> Result<Config, ConfigError> {\n    let text = std::fs::read_to_string(path)?;\n    parse_config(path, &text)\n}\n\nrift://source?namespace=local&path=src/lib.rs | lines 1-2 | page 1/1\ncontext: worktree=. (main worktree)\n\npub mod config;\npub mod error;\n"
    );
}

#[test]
fn sources_text_names_a_page_past_the_last() {
    let answer: rift_protocol::mcp_sources::SourcesToolResult = serde_json::from_value(json!({
        "context": {"value": "worktree=.", "worktree": "/work/example-project"},
        "sources": [
            {
                "source": "rift://source?namespace=local&path=src/lib.rs",
                "path": "src/lib.rs", "text": "", "page": 2, "pages": 1,
            },
            {
                "source": "rift://source?namespace=local&path=src/config.rs",
                "path": "src/config.rs", "first_line": 3, "last_line": 3,
                "text": "use std::path::Path;", "page": 2, "pages": 2,
            },
        ],
    }))
    .expect("sources answer");
    golden(
        &answer,
        &[
            "rift://source?namespace=local&path=src/lib.rs | page 2/1",
            "context: worktree=. (main worktree)",
            "",
            "rift://source?namespace=local&path=src/config.rs | lines 3-3 | page 2/2",
            "context: worktree=. (main worktree)",
            "",
            "use std::path::Path;",
        ],
    );
}

#[test]
fn sources_text_names_each_address_that_could_not_be_read() {
    let answer: rift_protocol::mcp_sources::SourcesToolResult = serde_json::from_value(json!({
        "context": {"value": "worktree=.", "worktree": "/work/example-project"},
        "sources": [
            {
                "source": "rift://source?namespace=local&path=src/gone.rs",
                "code": "resource_not_found", "message": "no such file; search first",
            },
            {
                "source": "rift://source?namespace=local&project=web&path=logo.png",
                "context": {"value": "worktree=.&project=web", "worktree": "/work/web"},
                "code": "content_unavailable", "message": "not\u{2028}text\u{202e}",
            },
        ],
    }))
    .expect("sources answer");
    let text = rendered(&answer);
    let (first, second) = text
        .split_once("\n\nrift://source?namespace=local&project=web&path=logo.png ")
        .expect("two entries");
    assert_eq!(
        first,
        "rift://source?namespace=local&path=src/gone.rs does not exist.\ncontext: worktree=. (main worktree)\n\nno such file; search first"
    );
    assert!(
        second.starts_with("could not be read.\ncontext: "),
        "{second}"
    );
    assert!(second.contains("project=web"), "{second}");
    assert!(
        second.ends_with("\n\nnot\\u{2028}text\\u{202e}\n"),
        "{second}"
    );
}
