use rift_protocol::documentation::{DocumentationContext, DocumentationHit};
use rift_protocol::error::{
    ErrorCause, ErrorCode, ErrorData, ErrorPhase, LimitEvidence, RetryDirective,
};
use rift_protocol::map::WorkspaceMap;
use rift_protocol::read::{
    CommitAuthor, DiagnosticContext, Documentation, DocumentationFormat, EdgeKind, ExactKind,
    Extensions, HistoryChange, HistoryCommit, HistoryEdge, Language, PackageIdentity, Pagination,
    ProjectPath, ReadWarning, RevisionId, Signature, SourceAddress, SourceKind, SourceLocationKind,
    Symbol, SymbolFqdn, SymbolHistory, SymbolKind, SymbolLookupHit, SymbolLookupResult,
    SymbolOrigin, SymbolVersionKind, TextRange,
};
use rift_protocol::revision::Revision;
use rift_protocol::search::{
    CommitHit, GraphHop, MatchedField, SearchHit, SearchHitTarget, SearchResult, SymbolChange,
};
use schemars::{JsonSchema, schema_for};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use strum::VariantArray;

use super::facts::{cut_hash, date_of, moment_of, spaced_name, wire_name, wire_names};
use super::{Render, text_of};
use crate::output::text::{INDENT_UNIT, OutputOverflow, TextError, TextWriter};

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
        fqdn: id.map(|id| SymbolFqdn::parse(id).expect("canonical symbol FQDN")),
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
        message_truncated: false,
        author: author(),
        timestamp: "2026-08-21T14:03:22+00:00".to_owned(),
        paths: vec![project_path("src/a.rs"), project_path("src/b.rs")],
        paths_truncated: false,
    }
}

fn commit_target(commit: CommitHit) -> SearchHit {
    search_hit(SearchHitTarget::Commit {
        commit: Box::new(commit),
    })
}

fn stale_index() -> ReadWarning {
    ReadWarning::StaleIndex {
        index_tree_revision: rift_protocol::read::TreeRevision("3f9a1c2e00000000.1".to_owned()),
        captured_tree_revision: rift_protocol::read::TreeRevision("3f9a1c2e00000000.2".to_owned()),
        detail: "index lags the captured tree".to_owned(),
    }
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
        "identity": "a".repeat(64),
        "source": {"source": {"kind": "project", "path": place}},
        "content_digest": "b".repeat(64),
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
            "revision": "c".repeat(64),
            "content_digest": "d".repeat(64),
            "origin": {"location": "project", "source_kind": "authored"},
            "format": "markdown",
            "media_type": "text/markdown",
            "selection": "workspace",
            "byte_length": 40
        },
        "documentation_revision": "3f9a1c2e"
    }))
    .expect("documentation hit deserializes")
}

fn documentation_hit() -> DocumentationHit {
    documentation_hit_at("docs/guide.md", 1, &["Guide"], None)
}

/// A hop from `a.rs/A` to `b.rs/B` of the given direction, derivation, and confidence.
fn hop(direction: &str, derivation: &str, confidence: Option<f64>) -> GraphHop {
    let mut edge = json!({
        "from": "rift://symbol/local/~/rust/app/a#A",
        "kind": "calls",
        "kinds": ["calls"],
        "to": "rift://symbol/local/~/rust/app/b#B",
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

fn symbol_hit() -> SymbolLookupHit {
    SymbolLookupHit {
        symbol: symbol(Some("rift://symbol/local/~/rust/app/a#A"), "A"),
        path: Some(project_path("a.rs")),
        unit: None,
        range: range(0, 9),
        line: 1,
        history: None,
        documentation: None,
    }
}

fn symbol_result(hits: Vec<SymbolLookupHit>, page: Pagination) -> SymbolLookupResult {
    SymbolLookupResult {
        hits,
        pagination: page,
        warnings: Vec::new(),
    }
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

const A_ID: &str = "rift://symbol/local/~/rust/app/a#A";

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
/// quotes `change_truncated` in backticks where the authored message does not.
fn owner_commit_answer() -> SearchResult {
    let mut answer = example::<SearchResult>(1);
    let SearchHitTarget::Commit { commit } = &mut answer.results[0].hit else {
        panic!("the second authored example is a commit hit");
    };
    commit.message = "Bound comparisons at 512 changed paths\n\nA comparison that reaches the bound answers from the paths that fit and warns `change_truncated`.\n".to_owned();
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
            "\t\trift://symbol/local/~/rust/app/config#load_config",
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
            "\tBound comparisons at 512 changed paths",
            "",
            "\tA comparison that reaches the bound answers from the paths that fit and warns `change_truncated`.",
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
            "\t\trift://symbol/local/~/rust/app/config#load_config",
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
            "\tBound comparisons at 512 changed paths",
            "",
            "\tA comparison that reaches the bound answers from the paths that fit and warns change_truncated.",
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
            "\trift://symbol/local/~/rust/app/a#A",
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
            Revision::parse("rift://revision/git/1f2080e49da12fee4431e6872630509355cd62d1")
                .expect("a commit revision"),
        ),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1 | history",
            "\trift://symbol/local/~/rust/app/a#A",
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
    let second = placed_symbol_hit(symbol(Some("rift://symbol/local/~/rust/app/a#B"), "B"));
    golden(
        &only_page(vec![first, second]),
        &[
            "2 results",
            "\t[1] struct A",
            "\t\ta.rs:1 | name",
            "\t\trift://symbol/local/~/rust/app/a#A",
            "",
            "\t\tstruct A {",
            "",
            "\t\t    x: u8,",
            "\t\t}",
            "\t[2] struct B",
            "\t\ta.rs:1 | name",
            "\t\trift://symbol/local/~/rust/app/a#B",
        ],
    );
}

#[test]
fn the_page_follows_the_page() {
    let item = || placed_symbol_hit(symbol(Some(A_ID), "A"));
    let body = [
        "\tstruct A",
        "\ta.rs:1 | name",
        "\trift://symbol/local/~/rust/app/a#A",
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
        Some("rift://symbol/local/~/rust/app/config#load_config"),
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
            "\trift://symbol/local/~/rust/app/config#load_config",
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
    let hidden = symbol(Some("rift://symbol/local/~/rust/app/a#B"), "B");
    golden(
        &only_page(vec![placed_symbol_hit(visible), placed_symbol_hit(hidden)]),
        &[
            "2 results",
            "\t[1] pub struct A",
            "\t\ta.rs:1 | name",
            "\t\trift://symbol/local/~/rust/app/a#A",
            "\t[2] struct B",
            "\t\ta.rs:1 | name",
            "\t\trift://symbol/local/~/rust/app/a#B",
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
        &[
            "1 result",
            "\tstruct A",
            "\trift://symbol/local/~/rust/app/a#A",
        ],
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
        ..search_hit(symbol_target(
            Some("rift://symbol/local/~/rust/app/a#B"),
            "B",
        ))
    };
    golden(
        &only_page(vec![with_line, without_line]),
        &[
            "2 results",
            "\t[1] struct A",
            "\t\trift://source?namespace=cargo&package=serde&path=lib.rs:3 | name",
            "\t\trift://symbol/local/~/rust/app/a#A",
            "\t[2] struct B",
            "\t\trift://source?namespace=cargo&package=serde&path=lib.rs",
            "\t\trift://symbol/local/~/rust/app/a#B",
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
            "\t\trift://symbol/local/~/rust/app/a#A",
            "\t[2] struct A",
            "\t\ta.rs:1 | name | score 2",
            "\t\trift://symbol/local/~/rust/app/a#A",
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
            "\trift://source?namespace=cargo&package=serde&path=lib.rs:3 | edge | score 1.5 | dependency rift://revision/cargo/serde@1.0.0 | generated | deprecated | test | document local",
            "\trift://symbol/local/~/rust/app/a#A",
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
        "rift://symbol/local/~/rust/app/a#A"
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
                runtime: "rustc".to_owned(),
                version: "1.98.1".to_owned(),
            }),
            source_kind: SourceKind::Authored,
        }),
        "stdlib rift://revision/stdlib/rustc@1.98.1"
    );
    assert_eq!(
        facts(SymbolOrigin {
            location: Some(SourceLocationKind::Stdlib),
            package: None,
            runtime: Some(rift_protocol::read::RuntimeIdentity {
                runtime: "rustc".to_owned(),
                version: "1.98".to_owned(),
            }),
            source_kind: SourceKind::Authored,
        }),
        "stdlib rustc@1.98",
        "a version no release revision spells keeps its plain form"
    );
}

#[test]
fn deprecated_test_and_document_local_are_written_only_when_they_hold() {
    let mut symbol = symbol(Some(A_ID), "A");
    symbol.kinds = vec![SymbolKind::Type, SymbolKind::Public];
    assert_eq!(
        facts_line(symbol.clone()),
        "rift://symbol/local/~/rust/app/a#A"
    );
    symbol.kinds.push(SymbolKind::Test);
    assert_eq!(facts_line(symbol.clone()), "test");
    symbol.kinds.push(SymbolKind::Deprecated);
    assert_eq!(facts_line(symbol.clone()), "deprecated | test");
    symbol.document_local = true;
    assert_eq!(facts_line(symbol), "deprecated | test | document local");
}

fn fixture_symbol_fqdn(at: &str) -> String {
    use rift_protocol::identity::{SymbolFqdn, SymbolNamespace};

    let (owner, path) = match at {
        LOAD_CONFIG => (SymbolNamespace::Local, vec!["app", "config", "load_config"]),
        RUN => (SymbolNamespace::Local, vec!["app", "app", "run"]),
        MAIN => (SymbolNamespace::Local, vec!["app", "main", "main"]),
        RELOAD_CONFIG => (
            SymbolNamespace::Local,
            vec!["app", "watch", "reload_config"],
        ),
        "src/serve.rs/serve" => (SymbolNamespace::Local, vec!["app", "serve", "serve"]),
        "src/serve.rs/handle" => (SymbolNamespace::Local, vec!["app", "serve", "handle"]),
        "src/lib.rs/Config" => (
            SymbolNamespace::Package {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "serde".to_owned(),
            },
            vec!["serde", "Config"],
        ),
        _ => panic!("the fixture supplies no canonical identity for {at}"),
    };
    let (&name, namespace) = path.split_last().expect("fixture declaration");
    SymbolFqdn::new(
        owner,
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
                Some("rift://symbol/local/~/rust/app/config#load_config"),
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
        ],
    );
}

#[test]
fn paths_that_share_a_prefix_share_its_kinds_and_children_follow_answer_order() {
    golden(
        &only_page(vec![reload_hit(), main_hit(), run_hit()]),
        &[
            "3 results",
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ called (providers: static)",
            "\t\t\tby fn reload_config()",
            "\t\t\tin src/watch.rs:41",
            "\t\t\tat rift://symbol/local/~/rust/app/watch#reload_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
            "",
            "\t\t\t↳ referenced (providers: static)",
            "\t\t\t\tby async fn main()",
            "\t\t\t\tin src/main.rs:9",
            "\t\t\t\tat rift://symbol/local/~/rust/app/main#main",
        ],
    );
}

#[test]
fn a_middle_symbol_without_a_hit_writes_its_identity_alone() {
    golden(
        &only_page(vec![main_hit()]),
        &[
            "1 result",
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
            "",
            "\t\t\t↳ referenced (providers: static)",
            "\t\t\t\tby async fn main()",
            "\t\t\t\tin src/main.rs:9",
            "\t\t\t\tat rift://symbol/local/~/rust/app/main#main",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
            "",
            "\t\t↳ called (providers: static)",
            "\t\t\tby fn reload_config()",
            "\t\t\tin src/watch.rs:41",
            "\t\t\tat rift://symbol/local/~/rust/app/watch#reload_config",
            "",
            "\tat rift://symbol/local/~/rust/app/serve#serve",
            "",
            "\t\t↳ calls (providers: static)",
            "\t\t\tfn handle()",
            "\t\t\tin src/serve.rs:5",
            "\t\t\tat rift://symbol/local/~/rust/app/serve#handle",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\t\trift://symbol/local/~/rust/app/a#A",
            "",
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
            "",
            "\t\t\t↳ referenced (providers: static)",
            "\t\t\t\tby async fn main()",
            "\t\t\t\tin src/main.rs:9",
            "\t\t\t\tat rift://symbol/local/~/rust/app/main#main",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\trift://symbol/local/~/rust/app/a#A",
            "",
            "\tpub fn load_config()",
            "\tin src/config.rs:10 | name",
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
        ],
    );
}

#[test]
fn a_root_that_is_no_hit_is_one_line_at_its_identity() {
    golden(
        &only_page(vec![run_hit()]),
        &[
            "1 result",
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
        ],
    );
}

#[test]
fn a_walk_symbol_whose_hit_is_not_a_symbol_writes_nothing() {
    let mut out = TextWriter::new(1 << 10);
    let mut lines = super::layout::Lines::walk_symbol(&mut out, 0, None);
    super::search::walk_symbol(&mut lines, &readme_hit(), super::walk::Labels::Root)
        .expect("a hit that is not a symbol writes nothing");
    assert_eq!(out.finish(), Ok(String::new()));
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:21",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\tat rift://symbol/local/~/rust/app/main#main",
            "",
            "\t\t↳ calls, has type, depends on (providers: static)",
            "\t\t\tfn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ called by, referenced by, type of (providers: static)",
            "\t\t\tfn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\tat rift://symbol/local/~/rust/app/main#main",
            "",
            "\t\t↳ probably implements (providers: static)",
            "\t\t\tfn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
            "",
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ probably implemented (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
            "",
            "\t\t↳ probably implemented (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ called (providers: static) | demo-indexer 0.6.1",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
    let root = "\tat rift://symbol/local/~/rust/app/config#load_config";
    let tail = [
        "\t\t\tin src/app.rs:20",
        "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
        "\t\t\tat rift://symbol/local/~/rust/app/app#run",
    ];
    let mut calls = vec![
        "1 result",
        "\tat rift://symbol/local/~/rust/app/main#main",
        "",
        "\t\t↳ calls (providers: static)",
        "\t\t\tfn run()",
    ];
    calls.extend(tail);
    golden(&only_page(vec![walked("calls")]), &calls);
    let mut annotated = vec![
        "1 result",
        "\tat rift://symbol/local/~/rust/app/main#main",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tname",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\trift://symbol/local/~/rust/app/a#A",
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
        rendered(&example::<SymbolLookupResult>(0)),
        rendered(&source_symbols(&syntax_fixture())),
        rendered(&error_data(ErrorCode::InternalError, "first")),
        rendered(&search_result(
            vec![readme_hit(), main_hit(), reload_hit()],
            pagination(0, 1),
            vec![stale_index()],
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
                "\tat rift://symbol/local/~/rust/app/config#load_config",
                "",
                &head,
                declaration,
                "\t\t\tin src/app.rs:20",
                "\t\t\tat rift://symbol/local/~/rust/app/app#run",
            ],
        );
    }
}

#[test]
fn a_symbol_writes_every_line_of_a_symbol_hit_at_its_further_line_indent() {
    let mut everything = signed_symbol(
        Some("rift://symbol/cargo/serde/~/rust/serde#Config"),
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
        change: Some(SymbolChange {
            kind: SymbolVersionKind::Moved,
            base_path: Some(project_path("old/lib.rs")),
            head_path: Some(project_path("new/lib.rs")),
        }),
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
            "\tat rift://symbol/local/~/rust/app/app#run",
            "",
            "\t\t↳ constructs (providers: static)",
            "\t\t\tstruct Config",
            "\t\t\tin rift://source?namespace=cargo&package=serde&path=lib.rs:3 | name | score 1.5 | dependency rift://revision/cargo/serde@1.0.0 | generated | deprecated | test | document local",
            "\t\t\tat rift://symbol/cargo/serde/~/rust/serde#Config",
            "\t\t\tSettings of a run.",
            "\t\t\tmoved | old/lib.rs → new/lib.rs",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20 | score 2",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
            "",
            "\t\t\t↳ referenced (providers: static)",
            "\t\t\t\tby async fn main()",
            "\t\t\t\tat rift://symbol/local/~/rust/app/main#main",
            "",
            "\t\t↳ called (providers: static)",
            "\t\t\tby fn reload_config()",
            "\t\t\tin src/watch.rs:41 | name",
            "\t\t\tat rift://symbol/local/~/rust/app/watch#reload_config",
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
            "\trift://symbol/local/~/rust/app/app#run",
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
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tby fn run()",
            "\t\t\tin src/app.rs:20",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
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
            "\trift://symbol/local/~/rust/app/a#A",
        ],
    );
}

#[test]
fn warnings_leave_the_edge_tree_text_unchanged() {
    let answer = search_result(
        vec![readme_hit(), main_hit()],
        pagination(0, 1),
        vec![stale_index()],
    );
    golden(
        &answer,
        &[
            "2 results",
            "\tREADME.md:3 | content",
            "\tReads configuration",
            "",
            "\tat rift://symbol/local/~/rust/app/config#load_config",
            "",
            "\t\t↳ referenced (providers: static)",
            "\t\t\tat rift://symbol/local/~/rust/app/app#run",
            "",
            "\t\t\t↳ referenced (providers: static)",
            "\t\t\t\tby async fn main()",
            "\t\t\t\tin src/main.rs:9",
            "\t\t\t\tat rift://symbol/local/~/rust/app/main#main",
        ],
    );
}

fn changed(kind: SymbolVersionKind, base: Option<&str>, head: Option<&str>) -> SearchHit {
    SearchHit {
        change: Some(SymbolChange {
            kind,
            base_path: base.map(project_path),
            head_path: head.map(project_path),
        }),
        ..placed_symbol_hit(symbol(Some(A_ID), "A"))
    }
}

#[test]
fn a_change_writes_its_kind_and_the_path_when_the_declaration_moved() {
    let hits = vec![
        changed(SymbolVersionKind::Moved, Some("old/a.rs"), Some("new/a.rs")),
        changed(
            SymbolVersionKind::SignatureChanged,
            Some("a.rs"),
            Some("a.rs"),
        ),
        changed(SymbolVersionKind::Introduced, None, Some("a.rs")),
        changed(SymbolVersionKind::Removed, Some("gone/a.rs"), None),
        changed(SymbolVersionKind::BodyChanged, None, None),
        changed(SymbolVersionKind::Introduced, None, Some("new/a.rs")),
    ];
    let output = rendered(&only_page(hits));
    assert_no_trailing_space(&output);
    let changes: Vec<&str> = output
        .lines()
        .filter(|line| line.starts_with("\t\t") && !line.contains(':'))
        .collect();
    assert_eq!(
        changes,
        [
            "\t\tmoved | old/a.rs → new/a.rs",
            "\t\tsignature changed",
            "\t\tintroduced",
            "\t\tremoved | gone/a.rs",
            "\t\tbody changed",
            "\t\tintroduced | new/a.rs",
        ]
    );
}

#[test]
fn source_follows_a_blank_line_after_the_last_fact_of_a_symbol_hit() {
    let hit = SearchHit {
        source: Some("struct A;".to_owned()),
        ..changed(SymbolVersionKind::Moved, Some("old/a.rs"), Some("a.rs"))
    };
    golden(
        &only_page(vec![hit]),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1 | name",
            "\trift://symbol/local/~/rust/app/a#A",
            "\tmoved | old/a.rs → a.rs",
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
    assert!(with_empty.ends_with("rift://symbol/local/~/rust/app/a#A\n\n\n"));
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
            "\t\trift://symbol/local/~/rust/app/a#A",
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
fn a_truncated_message_ends_with_the_truncation_line_directly_after_it() {
    let with_body = CommitHit {
        message_truncated: true,
        paths: Vec::new(),
        ..commit_hit()
    };
    let subject_only = CommitHit {
        message: "Fix the cache".to_owned(),
        message_truncated: true,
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
            "\t\tmessage truncated",
            "\t[2] 1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\t\tFix the cache",
            "\t\tmessage truncated",
        ],
    );
}

#[test]
fn truncated_paths_are_labelled_and_missing_paths_write_no_label() {
    let truncated = CommitHit {
        message: "Fix".to_owned(),
        paths_truncated: true,
        ..commit_hit()
    };
    golden(
        &commit_answer(truncated),
        &[
            "1 result",
            "\t1f2080e4 | Alice <alice@example.com> | 2026-08-21 14:03 +00:00",
            "\tFix",
            "",
            "\t2+ paths | truncated",
            "\t\tsrc/a.rs",
            "\t\tsrc/b.rs",
            "\t\t...",
        ],
    );
    let none = CommitHit {
        message: "Fix".to_owned(),
        paths: Vec::new(),
        paths_truncated: true,
        ..commit_hit()
    };
    let output = rendered(&commit_answer(none));
    assert!(!output.contains("paths"), "{output}");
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
    assert_eq!(date_of("2026-09-22T14:03:11Z"), "2026-09-22");
    assert_eq!(date_of("2026-09-22T14:03:11.5+01:00"), "2026-09-22");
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
        assert_eq!(date_of(malformed), malformed);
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
        cut_hash("rift://symbol/local/~/rust/app/a#A"),
        "rift://symbol/local/~/rust/app/a#A"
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
        Some("rift://symbol/local/~/rust/app/a#A"),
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
    let prefix = "1 result\n\tstruct A\n\ta.rs:1 | name\n\trift://symbol/local/~/rust/app/a#A\n\n";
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
    assert_eq!(
        spaced_name(&SymbolVersionKind::DecoratorsChanged).as_deref(),
        Ok("decorators changed")
    );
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
fn an_empty_symbol_lookup_answer_writes_the_header_alone() {
    golden(&symbol_result(Vec::new(), pagination(0, 0)), &["0 results"]);
}

/// The authored `symbols` example, which the owner's example matches.
#[test]
fn the_owner_symbol_lookup_example_with_documentation_and_history() {
    golden(
        &example::<SymbolLookupResult>(0),
        &[
            "1 result",
            "\tpub fn load_config(path: &Path) -> Result<Config, ConfigError>",
            "\tsrc/config.rs:10",
            "\trift://symbol/local/~/rust/app/config#load_config",
            "",
            "\tLoads the workspace configuration from `rift.toml`.",
            "",
            "\thistory:",
            "\t\t2026-08-21 | 1f2080e4 | changed in | signature changed | Alice <alice@example.com>",
            "\t\t\tReturn ConfigError from load_config",
            "\t\t2026-08-17 | 82590265 | introduced in | Alice <alice@example.com>",
            "\t\t\tAdd workspace configuration loading",
            "\t\tco changes | rift://symbol/local/~/rust/app/config#Config | 2 commits",
        ],
    );
}

#[test]
fn a_hit_ends_after_its_last_section() {
    golden(
        &symbol_result(vec![symbol_hit()], pagination(0, 1)),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
        ],
    );
}

#[test]
fn warnings_leave_symbol_page_text_unchanged() {
    let mut answer = symbol_result(vec![symbol_hit()], pagination(1, 4));
    answer.warnings = vec![ReadWarning::GlobalAccessDisabled];
    golden(
        &answer,
        &[
            "1 result | page 2/4, total 40 results",
            "\tstruct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
        ],
    );
}

#[test]
fn a_symbol_without_an_identity_shows_its_range_and_a_dependency_hit_its_unit() {
    let mut anonymous = symbol_hit();
    anonymous.symbol.fqdn = None;
    let mut dependency = symbol_hit();
    dependency.path = None;
    dependency.unit = Some(source_unit(
        "rift://source?namespace=cargo&package=serde&path=lib.rs",
    ));
    dependency.line = 3;
    golden(
        &symbol_result(vec![anonymous, dependency], pagination(0, 1)),
        &[
            "2 results",
            "\t[1] struct A",
            "\t\ta.rs:1",
            "\t\t0..9",
            "\t[2] struct A",
            "\t\trift://source?namespace=cargo&package=serde&path=lib.rs:3",
            "\t\trift://symbol/local/~/rust/app/a#A",
        ],
    );
}

#[test]
fn exceptional_facts_of_a_symbol_lookup_hit_share_one_line_without_score_and_distance() {
    let mut hit = symbol_hit();
    hit.symbol.origin = origin(
        Some(SourceLocationKind::Dependency),
        Some(package("serde", "1.0.0")),
        SourceKind::Generated,
    );
    hit.symbol.kinds = vec![SymbolKind::Deprecated, SymbolKind::Test];
    hit.symbol.document_local = true;
    hit.symbol.visibility = Some("pub".to_owned());
    golden(
        &symbol_result(vec![hit], pagination(0, 1)),
        &[
            "1 result",
            "\tpub struct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
            "\tdependency rift://revision/cargo/serde@1.0.0 | generated | deprecated | test | document local",
        ],
    );
}

#[test]
fn every_documentation_text_follows_in_order_and_blank_texts_are_skipped() {
    let mut hit = symbol_hit();
    hit.symbol.documentation = vec![
        documentation_text("First line.\nSecond line."),
        documentation_text(" \n"),
        documentation_text(""),
        documentation_text("Other text."),
    ];
    golden(
        &symbol_result(vec![hit], pagination(0, 1)),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
            "",
            "\tFirst line.",
            "\tSecond line.",
            "",
            "\tOther text.",
        ],
    );
}

fn context(references: &serde_json::Value, truncated: bool) -> DocumentationContext {
    serde_json::from_value(json!({
        "documentation_revision": "3f9a1c2e",
        "references": references,
        "truncated": truncated
    }))
    .expect("documentation context deserializes")
}

fn reference(hit: &DocumentationHit, excerpt: Option<&str>) -> serde_json::Value {
    let mut value = json!({
        "reference": {
            "identity": "e".repeat(64),
            "block": "a".repeat(64),
            "target": A_ID,
            "range": {"start": 0, "end": 1},
            "authored": "A",
            "evidence": "provider"
        },
        "documentation": hit
    });
    if let Some(excerpt) = excerpt {
        value["excerpt"] = json!(excerpt);
    }
    value
}

#[test]
fn the_documentation_context_lists_each_reference_with_its_excerpt() {
    let guide = documentation_hit_at("docs/guide.md", 12, &["Guide", "Install"], None);
    let readme = documentation_hit_at("README.md", 3, &[], None);
    let references = json!([
        reference(&guide, Some("Use `A`.\n\nThen run it.")),
        reference(&readme, None),
        reference(&readme, Some("")),
    ]);
    let mut hit = symbol_hit();
    hit.documentation = Some(context(&references, false));
    golden(
        &symbol_result(vec![hit], pagination(0, 1)),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
            "",
            "\tdocumentation:",
            "\t\tdocs/guide.md:12 | Guide > Install",
            "\t\t\tUse `A`.",
            "",
            "\t\t\tThen run it.",
            "\t\tREADME.md:3",
            "\t\tREADME.md:3",
        ],
    );
}

#[test]
fn only_truncated_empty_documentation_keeps_its_label() {
    let mut truncated = symbol_hit();
    truncated.documentation = Some(context(&json!([]), true));
    let mut empty = symbol_hit();
    empty.documentation = Some(context(&json!([]), false));
    golden(
        &symbol_result(vec![truncated, empty], pagination(0, 1)),
        &[
            "2 results",
            "\t[1] struct A",
            "\t\ta.rs:1",
            "\t\trift://symbol/local/~/rust/app/a#A",
            "",
            "\t\tdocumentation (truncated):",
            "\t[2] struct A",
            "\t\ta.rs:1",
            "\t\trift://symbol/local/~/rust/app/a#A",
        ],
    );
}

#[test]
fn documentation_context_warnings_leave_reference_text_unchanged() {
    let guide = documentation_hit_at("docs/guide.md", 2, &["Guide"], None);
    let mut context = context(&json!([reference(&guide, None)]), false);
    let warning = json!({
        "source": {"source": {"kind": "project", "path": "docs/a.md"}},
        "stage": "extract", "kind": "malformed_source", "count": 3});
    let truncated = json!({
        "source": {"source": {"kind": "project", "path": "docs/b.md"}},
        "stage": "source", "kind": "source_truncated", "count": 1});
    context.warnings = vec![
        serde_json::from_value(warning).expect("documentation warning deserializes"),
        serde_json::from_value(truncated).expect("documentation warning deserializes"),
    ];
    let mut hit = symbol_hit();
    hit.documentation = Some(context);
    golden(
        &symbol_result(vec![hit], pagination(0, 1)),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
            "",
            "\tdocumentation:",
            "\t\tdocs/guide.md:2 | Guide",
        ],
    );
}

#[test]
fn an_empty_documentation_context_with_a_warning_preserves_its_truncation_label() {
    let mut context = context(&json!([]), true);
    context.warnings = vec![
        serde_json::from_value(json!({
            "source": {"source": {"kind": "project", "path": "docs/a.md"}},
            "stage": "source", "kind": "source_unavailable", "count": 2}))
        .expect("documentation warning deserializes"),
    ];
    let mut hit = symbol_hit();
    hit.documentation = Some(context);
    golden(
        &symbol_result(vec![hit], pagination(0, 1)),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
            "",
            "\tdocumentation (truncated):",
        ],
    );
}

#[test]
fn a_symbol_lookup_value_holding_a_delimiter_is_quoted_and_others_stay_bare() {
    let guide = documentation_hit_at("docs/guide.md", 2, &["Step 1: Install", "a | b"], None);
    let mut hit = symbol_hit();
    hit.documentation = Some(context(&json!([reference(&guide, None)]), false));
    let mut moved = history_commit("aaaaaaaa11", "src/a | b.rs", None);
    moved.author = CommitAuthor {
        name: "Ops: \"bot\" \\ team".to_owned(),
        email: "ops@example.com".to_owned(),
    };
    let moved = HistoryEdge::RenamedFrom {
        commit: moved,
        from: project_path("old: a.rs"),
    };
    let mut odd_time = history_commit("bbbbbbbb22", "a.rs", None);
    odd_time.timestamp = "day 1: noon".to_owned();
    let odd_time = HistoryEdge::IntroducedIn { commit: odd_time };
    hit.history = Some(history(vec![moved, odd_time], true));
    golden(
        &symbol_result(vec![hit], pagination(0, 1)),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
            "",
            "\tdocumentation:",
            "\t\tdocs/guide.md:2 | \"Step 1: Install > a | b\"",
            "",
            "\thistory:",
            "\t\t2026-08-21 | aaaaaaaa | renamed from | \"old: a.rs\" | \"Ops: \\\"bot\\\" \\\\ team <ops@example.com>\" | \"src/a | b.rs\"",
            "\t\t\"day 1: noon\" | bbbbbbbb | introduced in | Alice <alice@example.com>",
        ],
    );
}

#[test]
fn a_search_value_holding_a_delimiter_is_quoted_and_others_stay_bare() {
    let mut moved = changed(
        SymbolVersionKind::Moved,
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
            "\t\trift://symbol/local/~/rust/app/a#A",
            "\t\tmoved | \"old: a.rs\" → \"new | a.rs\"",
            "\t[2] struct A",
            "\t\tsrc/a:b|c.rs:1 | name",
            "\t\trift://symbol/local/~/rust/app/a#A",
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

/// One history commit at the full commit id `revision` pads with zeros.
fn history_commit(revision: &str, path: &str, summary: Option<&str>) -> HistoryCommit {
    HistoryCommit {
        revision: Revision::commit(&format!("{revision:0<40}")).expect("a hex commit id"),
        path: project_path(path),
        timestamp: "2026-08-21T14:03:22+00:00".to_owned(),
        summary: summary.map(str::to_owned),
        author: author(),
    }
}

/// The commit edge `kind` names at one history commit; a `moved` declaration came from
/// `old.rs`.
fn version(
    revision: &str,
    path: &str,
    kind: SymbolVersionKind,
    summary: Option<&str>,
) -> HistoryEdge {
    let commit = history_commit(revision, path, summary);
    let changed = |change| HistoryEdge::ChangedIn {
        commit: commit.clone(),
        change,
    };
    match kind {
        SymbolVersionKind::Introduced => HistoryEdge::IntroducedIn { commit },
        SymbolVersionKind::Removed => HistoryEdge::RemovedIn { commit },
        SymbolVersionKind::Moved => HistoryEdge::RenamedFrom {
            commit,
            from: project_path("old.rs"),
        },
        SymbolVersionKind::BodyChanged => changed(HistoryChange::BodyChanged),
        SymbolVersionKind::SignatureChanged => changed(HistoryChange::SignatureChanged),
        SymbolVersionKind::DecoratorsChanged => changed(HistoryChange::DecoratorsChanged),
    }
}

fn history(edges: Vec<HistoryEdge>, complete: bool) -> SymbolHistory {
    SymbolHistory {
        symbol: SymbolFqdn::parse(A_ID).expect("canonical symbol FQDN"),
        edges,
        complete,
        co_changes_truncated: None,
    }
}

#[test]
fn history_lists_edges_and_marks_an_incomplete_history() {
    let mut complete = symbol_hit();
    complete.history = Some(history(
        vec![
            version(
                "1f2080e49da12fee",
                "a.rs",
                SymbolVersionKind::BodyChanged,
                Some("Fix\nit"),
            ),
            version("2b", "a.rs", SymbolVersionKind::Introduced, None),
        ],
        true,
    ));
    let mut incomplete = symbol_hit();
    incomplete.history = Some(history(Vec::new(), false));
    golden(
        &symbol_result(vec![complete, incomplete], pagination(0, 1)),
        &[
            "2 results",
            "\t[1] struct A",
            "\t\ta.rs:1",
            "\t\trift://symbol/local/~/rust/app/a#A",
            "",
            "\t\thistory:",
            "\t\t\t2026-08-21 | 1f2080e4 | changed in | body changed | Alice <alice@example.com>",
            "\t\t\t\tFix\\nit",
            "\t\t\t2026-08-21 | 2b000000 | introduced in | Alice <alice@example.com>",
            "\t[2] struct A",
            "\t\ta.rs:1",
            "\t\trift://symbol/local/~/rust/app/a#A",
            "",
            "\t\thistory (incomplete):",
        ],
    );
}

#[test]
fn a_release_history_lists_each_release_version_with_its_edge() {
    let release = |version: &str| {
        Revision::parse(&format!("rift://revision/cargo/demo@{version}"))
            .expect("a release revision")
    };
    let mut hit = symbol_hit();
    hit.history = Some(history(
        vec![
            HistoryEdge::RemovedInRelease {
                revision: release("2.0.0"),
            },
            HistoryEdge::ChangedInRelease {
                revision: release("1.1.0"),
                change: HistoryChange::SignatureChanged,
            },
            HistoryEdge::IntroducedInRelease {
                revision: release("1.0.0"),
            },
        ],
        false,
    ));
    golden(
        &symbol_result(vec![hit], pagination(0, 1)),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
            "",
            "\thistory (incomplete):",
            "\t\t2.0.0 | removed in release",
            "\t\t1.1.0 | changed in release | signature changed",
            "\t\t1.0.0 | introduced in release",
        ],
    );
}

#[test]
fn a_truncated_co_change_count_writes_one_line_after_the_edges() {
    let mut hit = symbol_hit();
    let mut truncated = history(
        vec![HistoryEdge::CoChanges {
            symbol: SymbolFqdn::parse("rift://symbol/local/~/rust/app/b#B")
                .expect("canonical symbol FQDN"),
            commits: 3,
        }],
        true,
    );
    truncated.co_changes_truncated = Some(rift_protocol::read::CoChangeTruncation {
        commits_past_bound: 1,
        symbols_past_bound: 4,
    });
    hit.history = Some(truncated);
    golden(
        &symbol_result(vec![hit], pagination(0, 1)),
        &[
            "1 result",
            "\tstruct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
            "",
            "\thistory:",
            "\t\tco changes | rift://symbol/local/~/rust/app/b#B | 3 commits",
            "\t\tco-changes truncated: 1 commits past bound, 4 symbols past bound",
        ],
    );
}

#[test]
fn a_commit_edge_names_its_path_only_when_it_differs_from_the_hit() {
    let mut hit = symbol_hit();
    hit.history = Some(history(
        vec![
            version("aaaaaaaa11", "b/a.rs", SymbolVersionKind::Moved, None),
            version("bbbbbbbb22", "a.rs", SymbolVersionKind::Introduced, None),
        ],
        true,
    ));
    let mut dependency = symbol_hit();
    dependency.path = None;
    dependency.unit = Some(source_unit(
        "rift://source?namespace=cargo&package=serde&path=lib.rs",
    ));
    dependency.history = Some(history(
        vec![version(
            "cccccccc33",
            "a.rs",
            SymbolVersionKind::Removed,
            None,
        )],
        true,
    ));
    let output = rendered(&symbol_result(vec![hit, dependency], pagination(0, 1)));
    assert_no_trailing_space(&output);
    assert!(
        output.contains("aaaaaaaa | renamed from | old.rs | Alice <alice@example.com> | b/a.rs\n"),
        "{output}"
    );
    assert!(
        output.contains("bbbbbbbb | introduced in | Alice <alice@example.com>\n"),
        "{output}"
    );
    assert!(
        output.contains("cccccccc | removed in | Alice <alice@example.com> | a.rs\n"),
        "{output}"
    );
}

#[test]
fn sections_come_in_order_documentation_text_context_history() {
    let guide = documentation_hit_at("docs/guide.md", 2, &["Guide"], None);
    let mut hit = symbol_hit();
    hit.symbol.documentation = vec![documentation_text("Text.")];
    hit.documentation = Some(context(&json!([reference(&guide, None)]), false));
    hit.history = Some(history(
        vec![version(
            "1f2080e49d",
            "a.rs",
            SymbolVersionKind::Introduced,
            None,
        )],
        true,
    ));
    let output = rendered(&symbol_result(vec![hit], pagination(0, 1)));
    assert_no_trailing_space(&output);
    assert_eq!(
        output,
        text(&[
            "1 result",
            "\tstruct A",
            "\ta.rs:1",
            "\trift://symbol/local/~/rust/app/a#A",
            "",
            "\tText.",
            "",
            "\tdocumentation:",
            "\t\tdocs/guide.md:2 | Guide",
            "",
            "\thistory:",
            "\t\t2026-08-21 | 1f2080e4 | introduced in | Alice <alice@example.com>",
        ])
    );
}

#[test]
fn several_symbol_lookup_hits_have_markers_and_indent() {
    let mut first = symbol_hit();
    first.symbol.documentation = vec![documentation_text("Doc.")];
    let mut second = symbol_hit();
    second.symbol = signed_symbol(Some("rift://symbol/local/~/rust/app/b#B"), "B", "struct B;");
    second.path = Some(project_path("b.rs"));
    golden(
        &symbol_result(vec![first, second], pagination(0, 1)),
        &[
            "2 results",
            "\t[1] struct A",
            "\t\ta.rs:1",
            "\t\trift://symbol/local/~/rust/app/a#A",
            "",
            "\t\tDoc.",
            "\t[2] struct B;",
            "\t\tb.rs:1",
            "\t\trift://symbol/local/~/rust/app/b#B",
        ],
    );
}

#[test]
fn control_characters_in_symbol_lookup_facts_are_escaped() {
    let mut hit = symbol_hit();
    hit.symbol = signed_symbol(Some(A_ID), "A", "fn a()\n\u{1b}");
    hit.history = Some(history(
        vec![version(
            "1f2080e49d",
            "a.rs",
            SymbolVersionKind::Introduced,
            Some("a\tb"),
        )],
        true,
    ));
    let output = rendered(&symbol_result(vec![hit], pagination(0, 1)));
    assert!(output.contains("\n\tfn a()\\n\\u{1b}\n"), "{output}");
    assert!(output.contains("\n\t\t\ta\\tb\n"), "{output}");
}

/// One symbol's declarations and the source read that places their syntax.
struct SyntaxFixture {
    fqdn: SymbolFqdn,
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
        fqdn: SymbolFqdn::parse("rift://symbol/local/~/rust/app/config#Config")
            .expect("canonical symbol FQDN"),
        revision: Revision::parse("rift://revision/tree/4e1b6c1ab5d6ddbd.1764460800000123")
            .expect("tree revision"),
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
    let revision = RevisionIri::parse(&fixture.revision.to_string()).expect("syntax revision");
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
        answer,
        view: None,
        pagination: Some(Pagination::new(1, count as u64, count as u64)),
        revision: Some(fixture.revision.clone()),
        warnings: fixture.warnings.clone(),
    }))
    .into()
}

fn source_symbols(fixture: &SyntaxFixture) -> rift_protocol::mcp_symbol::SymbolsResult {
    use rift_protocol::mcp_symbol::{FoundSymbol, SymbolContribution, SymbolResult, SymbolsResult};
    let mut symbol = symbol(Some(fixture.fqdn.as_str()), "load_config");
    symbol.documentation.clear();
    SymbolsResult {
        symbols: vec![SymbolResult::Found(Box::new(FoundSymbol {
            symbol: Box::new(symbol.clone()),
            revision: fixture.revision.clone(),
            pagination: fixture.pagination.clone(),
            declarations: fixture
                .declarations
                .iter()
                .map(|declaration| SymbolContribution {
                    binding: rift_protocol::symbol_read::SymbolContribution {
                        origin: symbol.origin.clone(),
                        path: declaration
                            .span
                            .unit
                            .local_path()
                            .map(|path| ProjectPath(path.to_owned())),
                        unit: None,
                        range: declaration.span.range.clone(),
                        line: 1,
                        signature_indices: Vec::new(),
                        type_indices: Vec::new(),
                        documentation_indices: Vec::new(),
                    },
                    source: Some(declaration.clone()),
                    edges: Vec::new(),
                })
                .collect(),
            history: None,
            documentation: None,
            warnings: fixture.warnings.clone(),
        }))],
    }
}

// Symbol source answers.

#[test]
fn contributions_render_declaration_location_and_source_without_an_empty_edges_heading() {
    let answer = syntax_fixture();
    let text = rendered(&source_symbols(&answer));
    let declaration = &answer.declarations[0];
    assert!(text.contains("contribution:"), "{text}");
    assert!(text.contains("src/config.rs:1 | bytes "), "{text}");
    for line in declaration.text.lines() {
        assert!(text.contains(line), "{text}");
    }
    assert!(text.contains("source:\n"), "{text}");
    assert!(!text.contains("edges:"), "{text}");
    assert!(!text.contains("index "), "{text}");
}

/// A `symbols` answer of one symbol with one declaration listing `edges`.
fn symbol_with_edges(
    edges: Vec<rift_protocol::mcp_symbol::ContributionEdges>,
) -> rift_protocol::mcp_symbol::SymbolsResult {
    use rift_protocol::mcp_symbol::{FoundSymbol, SymbolContribution, SymbolResult, SymbolsResult};
    SymbolsResult {
        symbols: vec![SymbolResult::Found(Box::new(FoundSymbol {
            declarations: vec![SymbolContribution {
                binding: rift_protocol::symbol_read::SymbolContribution {
                    origin: symbol(Some(A_ID), "A").origin,
                    path: Some(project_path("src/config.rs")),
                    unit: None,
                    range: range(218, 361),
                    line: 11,
                    signature_indices: Vec::new(),
                    type_indices: Vec::new(),
                    documentation_indices: Vec::new(),
                },
                source: None,
                edges,
            }],
            symbol: Box::new(symbol(Some(A_ID), "A")),
            revision: tree_revision(),
            pagination: Pagination::new(1, 10, 1),
            history: None,
            documentation: None,
            warnings: Vec::new(),
        }))],
    }
}

#[test]
fn every_answer_lays_out_edges_alike_with_the_details_it_has() {
    use rift_protocol::mcp_edges::{EdgesResult, SymbolEdge, SymbolEdges};
    use rift_protocol::mcp_symbol::{ContributionEdge, ContributionEdges};
    use rift_protocol::read::TraversalDirection;
    let module = "rift://symbol/local/~/rust/app/config";
    let parse = "rift://symbol/local/~/rust/app/config#parse_config";
    let read = "rift://symbol/stdlib/rust/~/rust/std/fs#read_to_string";
    let fqdn = |symbol: &str| SymbolFqdn::parse(symbol).expect("canonical symbol FQDN");

    // Without details: the contributions and edges answers list each direction uncounted and unplaced.
    let edge = |direction, kind: &str, symbol: &str| SymbolEdge {
        direction,
        kind: ExactKind(kind.to_owned()),
        symbol: fqdn(symbol),
    };
    let edges = vec![
        edge(TraversalDirection::Out, "calls", parse),
        edge(TraversalDirection::In, "contains", module),
        edge(TraversalDirection::Out, "calls", read),
    ];
    let bare = format!(
        "\nedges:\n\tin:\n\t\tcontains | {module}\n\tout:\n\t\tcalls | {parse}\n\t\tcalls | {read}\n"
    );
    let mut contributions = EdgesResult {
        symbols: vec![SymbolEdges::Found {
            fqdn: syntax_fixture().fqdn,
            revision: tree_revision(),
            origin: None,
            edges: edges.clone(),
            warnings: Vec::new(),
        }],
    };
    let contributions_text = rendered(&contributions);
    assert_no_trailing_space(&contributions_text);
    assert!(contributions_text.contains(&bare), "{contributions_text}");
    assert!(
        !contributions_text.contains("note:"),
        "{contributions_text}"
    );
    let edges_text = rendered(&EdgesResult {
        symbols: vec![SymbolEdges::Found {
            origin: None,
            fqdn: syntax_fixture().fqdn,
            revision: tree_revision(),
            edges,
            warnings: Vec::new(),
        }],
    });
    assert!(edges_text.contains(&bare), "{edges_text}");

    // With details: a symbols declaration counts each direction and places each symbol it can.
    let placed = |kind: &str, symbol: &str, place: Option<(&str, u64)>| ContributionEdge {
        kind: ExactKind(kind.to_owned()),
        fqdn: fqdn(symbol),
        path: place.map(|(path, _)| project_path(path)),
        unit: None,
        line: place.map(|(_, line)| line),
    };
    let symbols = symbol_with_edges(vec![
        ContributionEdges {
            direction: TraversalDirection::In,
            total: 1,
            shown: 1,
            edges: vec![placed("contains", module, Some(("src/lib.rs", 1)))],
        },
        ContributionEdges {
            direction: TraversalDirection::Out,
            total: 6,
            shown: 2,
            edges: vec![
                placed("calls", parse, Some(("src/config.rs", 21))),
                placed("calls", read, None),
            ],
        },
    ]);
    let symbols_text = rendered(&symbols);
    assert!(
        symbols_text.contains(&format!(
            "\tin: 1/1\n\t\tcontains | {module} | src/lib.rs:1\n\
             \tout: 2/6\n\t\tcalls | {parse} | src/config.rs:21\n\t\tcalls | {read}\n"
        )),
        "{symbols_text}"
    );
    assert!(
        symbols_text.ends_with("\nnote: to show more edges, use search or edges tool.\n"),
        "{symbols_text}"
    );

    if let SymbolEdges::Found { edges, .. } = &mut contributions.symbols[0] {
        edges.clear();
    }
    let empty = rendered(&contributions);
    assert!(
        !empty.contains("edges:") && !empty.contains("in:"),
        "{empty}"
    );
}

#[test]
fn contributions_render_empty_declarations_and_continuation() {
    let mut answer = syntax_fixture();
    answer.declarations.clear();
    answer.pagination = Pagination::new(2, 10, 20);
    let text = rendered(&source_symbols(&answer));
    assert!(!text.contains("source:"));
    assert!(text.contains("page 2/2, total 20 results"));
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

#[test]
fn a_failure_message_with_a_line_feed_stays_on_one_line() {
    let error = error_data(ErrorCode::InternalError, "first\nerror cancelled\t \u{1b}");
    golden(
        &error,
        &[
            "error - internal error",
            "first\\nerror cancelled\\t \\u{1b}",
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
    let symbol_fqdn = "rift://symbol/local/~/rust/rift_server/read#ReadService/read_source";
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
    let mut symbols = symbol_hit();
    symbols.symbol.fqdn = Some(SymbolFqdn::parse(symbol_fqdn).expect("canonical symbol FQDN"));
    let symbols = rendered(&symbol_result(vec![symbols], pagination(0, 1)));
    assert!(
        symbols.lines().any(|line| line == entry(symbol_fqdn)),
        "{symbols}"
    );
    let mut answer = syntax_fixture();
    answer.fqdn = SymbolFqdn::parse(symbol_fqdn).expect("canonical symbol FQDN");
    let contributions = rendered(&source_symbols(&answer));
    assert!(
        contributions
            .lines()
            .next()
            .is_some_and(|title| title.ends_with(symbol_fqdn)),
        "{contributions}"
    );
    let mut commit = commit_hit();
    commit.revision = RevisionId("main^2".to_owned());
    let by_branch = rendered(&commit_answer(commit));
    assert!(by_branch.contains("\n\tmain^2 | "), "{by_branch}");
}

// Limits.

#[test]
fn an_answer_over_the_byte_limit_yields_no_text() {
    let answer = example::<SearchResult>(0);
    let full = rendered(&answer);
    let mut exact = TextWriter::new(full.len());
    answer.render(&mut exact).expect("exact fit renders");
    assert_eq!(exact.finish(), Ok(full.clone()));
    let mut tight = TextWriter::new(full.len() - 1);
    let failure = answer.render(&mut tight).expect_err("one byte over");
    assert_eq!(
        failure,
        TextError::Overflow(OutputOverflow {
            limit: full.len() - 1
        })
    );
    assert_eq!(tight.finish(), Err(failure));
}

/// Byte length stands in for model tokens: the repository carries no tokenizer, so this checks
/// bytes only, and the token measurement lives in the change report.
#[test]
fn the_compact_text_of_every_authored_example_is_shorter_in_bytes_than_its_json_text() {
    assert_text_shorter_than_json::<SearchResult>();
    assert_text_shorter_than_json::<SymbolLookupResult>();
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
    measure_allocations::<SymbolLookupResult>("symbols");
    measure_answers("symbols_sources", vec![source_symbols(&syntax_fixture())]);
    measure_answers("search_syntax", vec![syntax_query(&syntax_fixture())]);
}

#[test]
fn canonical_symbol_render_keeps_source_less_object_without_physical_bindings() {
    use rift_protocol::mcp_symbol::{FoundSymbol, SymbolResult};
    let id =
        SymbolFqdn::parse("rift://symbol/local/~/rust/app/a#A").expect("modeled local identity");
    let answer = SymbolResult::Found(Box::new(FoundSymbol {
        symbol: Box::new(symbol(Some(id.as_str()), "A")),
        revision: tree_revision(),
        declarations: Vec::new(),
        pagination: Pagination::new(1, 10, 0),
        history: None,
        documentation: None,
        warnings: Vec::new(),
    }));
    assert_eq!(rendered(&answer), format!("{}\n", id.as_str()));
}

#[test]
fn canonical_symbol_render_keeps_binding_location_and_declaration_continuation() {
    use rift_protocol::mcp_symbol::{FoundSymbol, SymbolContribution, SymbolResult};
    use rift_protocol::read::{SourceExcerpt, SourceUnitSpan};
    let id = "rift://symbol/local/~/rust/app/a#A";
    let mut logical = symbol(Some(id), "A");
    logical.documentation.push(Documentation {
        format: DocumentationFormat::Plain,
        text: "A declaration.".to_owned(),
    });
    let source = "// original\nstruct A;";
    let span = range(0, source.len() as u64);
    let answer = SymbolResult::Found(Box::new(FoundSymbol {
        declarations: vec![SymbolContribution {
            binding: rift_protocol::symbol_read::SymbolContribution {
                origin: logical.origin.clone(),
                path: Some(project_path("a.rs")),
                unit: None,
                range: span.clone(),
                line: 1,
                signature_indices: Vec::new(),
                type_indices: Vec::new(),
                documentation_indices: vec![0],
            },
            source: Some(SourceExcerpt {
                span: SourceUnitSpan {
                    unit: SourceAddress::local_file("a.rs").expect("local file"),
                    range: span,
                },
                text: source.to_owned(),
            }),
            edges: Vec::new(),
        }],
        symbol: Box::new(logical),
        revision: tree_revision(),
        pagination: Pagination::new(2, 1, 2),
        history: None,
        documentation: None,
        warnings: Vec::new(),
    }));
    assert_eq!(
        rendered(&answer),
        format!(
            "{id}\npage 2/2, total 2 results\ncontribution:\n\ta.rs:1 | bytes 0..{}\n\tsource:\n\t\t// original\n\t\tstruct A;\n\tdoc:\n\t\tA declaration.\n",
            source.len()
        )
    );
}

/// Asserts that `text` holds each edge direction and edge line the JSON of `answer` carries.
fn assert_text_carries_each_json_edge(
    text: &str,
    answer: &rift_protocol::mcp_symbol::SymbolsResult,
) {
    let json = serde_json::to_value(answer).expect("answer serializes");
    for direction in json["symbols"][0]["declarations"][0]["edges"]
        .as_array()
        .expect("edge directions")
    {
        let name = direction["direction"].as_str().expect("direction");
        assert!(text.contains(&format!(
            "\t{name}: {}/{}\n",
            direction["shown"], direction["total"]
        )));
        for edge in direction["edges"].as_array().expect("edges") {
            let line = format!(
                "\t\t{} | {} | {}:{}\n",
                edge["kind"].as_str().expect("kind"),
                edge["fqdn"].as_str().expect("fqdn"),
                edge["path"].as_str().expect("path"),
                edge["line"]
            );
            assert!(text.contains(&line), "{line}");
        }
    }
}

#[test]
fn symbols_render_each_contribution_edge_direction_with_shown_and_total() {
    use rift_protocol::mcp_symbol::{
        ContributionEdge, ContributionEdges, FoundSymbol, SymbolContribution, SymbolResult,
        SymbolsResult,
    };
    use rift_protocol::read::TraversalDirection;
    let id = "rift://symbol/local/~/rust/example_project/config#load_config";
    let main = "rift://symbol/local/~/rust/example_project#main";
    let init = "rift://symbol/local/~/rust/example_project#init";
    let parse = "rift://symbol/local/~/rust/example_project/config#parse_config";
    let edge = |fqdn: &str, path: &str, line| ContributionEdge {
        kind: ExactKind("calls".to_owned()),
        fqdn: SymbolFqdn::parse(fqdn).expect("canonical symbol FQDN"),
        path: Some(project_path(path)),
        unit: None,
        line: Some(line),
    };
    let mut logical = symbol(Some(id), "load_config");
    logical.documentation.push(Documentation {
        format: DocumentationFormat::Plain,
        text: "Loads the workspace configuration from `rift.toml`.".to_owned(),
    });
    let contribution = |edges| SymbolContribution {
        binding: rift_protocol::symbol_read::SymbolContribution {
            origin: logical.origin.clone(),
            path: Some(project_path("src/config.rs")),
            unit: None,
            range: range(218, 361),
            line: 11,
            signature_indices: Vec::new(),
            type_indices: Vec::new(),
            documentation_indices: vec![0],
        },
        source: None,
        edges,
    };
    let found = |edges| {
        SymbolResult::Found(Box::new(FoundSymbol {
            declarations: vec![contribution(edges)],
            symbol: Box::new(logical.clone()),
            revision: tree_revision(),
            pagination: Pagination::new(1, 10, 1),
            history: None,
            documentation: None,
            warnings: Vec::new(),
        }))
    };
    let answer = SymbolsResult {
        symbols: vec![found(vec![
            ContributionEdges {
                direction: TraversalDirection::In,
                total: 5,
                shown: 2,
                edges: vec![edge(main, "src/main.rs", 18), edge(init, "src/lib.rs", 32)],
            },
            ContributionEdges {
                direction: TraversalDirection::Out,
                total: 1,
                shown: 1,
                edges: vec![edge(parse, "src/config.rs", 24)],
            },
        ])],
    };
    let text = rendered(&answer);
    assert_eq!(
        text,
        format!(
            "{id}\ncontribution:\n\tsrc/config.rs:11 | bytes 218..361\n\tdoc:\n\t\tLoads the workspace configuration from `rift.toml`.\n\
             \tin: 2/5\n\t\tcalls | {main} | src/main.rs:18\n\t\tcalls | {init} | src/lib.rs:32\n\
             \tout: 1/1\n\t\tcalls | {parse} | src/config.rs:24\n\
             \nnote: to show more edges, use search or edges tool.\n"
        )
    );
    assert_no_trailing_space(&text);
    assert_text_carries_each_json_edge(&text, &answer);

    let complete = SymbolsResult {
        symbols: vec![found(vec![ContributionEdges {
            direction: TraversalDirection::Out,
            total: 1,
            shown: 1,
            edges: vec![edge(parse, "src/config.rs", 24)],
        }])],
    };
    let text = rendered(&complete);
    assert!(
        text.ends_with(&format!(
            "\tout: 1/1\n\t\tcalls | {parse} | src/config.rs:24\n"
        )),
        "{text}"
    );
    assert!(!text.contains("in:") && !text.contains("note:"), "{text}");
    let bare = rendered(&SymbolsResult {
        symbols: vec![found(Vec::new())],
    });
    assert!(!bare.contains("in:") && !bare.contains("out:"), "{bare}");
}

#[test]
fn edges_render_groups_each_symbol_under_in_and_out() {
    use rift_protocol::mcp_edges::{EdgesResult, SymbolEdge, SymbolEdges};
    use rift_protocol::read::TraversalDirection;
    let id = "rift://symbol/local/~/rust/app/a#A";
    let other = "rift://symbol/local/~/rust/app/d#D";
    let first = "rift://symbol/local/~/rust/app/b#B";
    let second = "rift://symbol/local/~/rust/app/c#C";
    let missing = "rift://symbol/local/~/rust/app/e#E";
    let unread = "rift://symbol/local/~/rust/app/f#F";
    let edge = |direction, kind: &str, symbol: &str| SymbolEdge {
        direction,
        kind: ExactKind(kind.to_owned()),
        symbol: SymbolFqdn::parse(symbol).expect("canonical symbol FQDN"),
    };
    let answer = EdgesResult {
        symbols: vec![
            SymbolEdges::Found {
                origin: None,
                fqdn: SymbolFqdn::parse(id).expect("canonical symbol FQDN"),
                revision: tree_revision(),
                edges: vec![
                    edge(TraversalDirection::In, "references", second),
                    edge(TraversalDirection::Out, "calls", first),
                    edge(TraversalDirection::Out, "calls", second),
                ],
                warnings: Vec::new(),
            },
            SymbolEdges::Found {
                origin: None,
                fqdn: SymbolFqdn::parse(other).expect("canonical symbol FQDN"),
                revision: tree_revision(),
                edges: Vec::new(),
                warnings: Vec::new(),
            },
            SymbolEdges::Missing {
                fqdn: SymbolFqdn::parse(missing).expect("canonical symbol FQDN"),
                revision: tree_revision(),
                origin: None,
                warnings: Vec::new(),
            },
            SymbolEdges::unavailable(
                SymbolFqdn::parse(unread).expect("canonical symbol FQDN"),
                rift_protocol::symbol_read::SymbolUnavailableReason::ReadFailed,
            ),
        ],
    };
    assert_eq!(
        rendered(&answer),
        format!(
            "{id}\nedges:\n\tin:\n\t\treferences | {second}\n\tout:\n\t\tcalls | {first}\n\t\tcalls | {second}\n\n{other}\n\nsymbol not found: {missing}\n\nunavailable | ReadFailed\n{unread}\n"
        )
    );
}

#[test]
fn canonical_read_render_keeps_missing_and_unavailable_distinct() {
    use rift_protocol::mcp_symbol::SymbolResult;
    use rift_protocol::symbol_read::SymbolUnavailableReason;
    let id =
        SymbolFqdn::parse("rift://symbol/local/~/rust/app/a#A").expect("modeled local identity");
    let missing = SymbolResult::Missing {
        symbol_not_found: rift_protocol::mcp_symbol::MissingSymbol {
            message: format!("Symbol {} not found.", id.as_str()),
            fqdn: id.clone(),
            alternatives: Vec::new(),
        },
        revision: tree_revision(),
        origin: None,
        warnings: Vec::new(),
    };
    let unavailable = SymbolResult::Unavailable {
        fqdn: id,
        revision: None,
        reason: SymbolUnavailableReason::IndexPreparing,
        warnings: Vec::new(),
    };
    assert_eq!(
        rendered(&missing),
        format!(
            "Symbol {} not found.\nPlease check you're passing the symbol name correctly.\n",
            "rift://symbol/local/~/rust/app/a#A",
        )
    );
    let text = rendered(&unavailable);
    assert!(text.contains("Indexing in progress, please try again in several seconds."));
    assert!(!text.contains("revision "));
}

fn local_preparation(prepared: u64, total: Option<u64>) -> ReadWarning {
    ReadWarning::LocalIndexPreparing {
        prepared,
        total,
        ready_in: None,
        detail: "selected local files are still being prepared".to_owned(),
    }
}

fn pattern_preparation(prepared: u64, total: u64) -> ReadWarning {
    ReadWarning::PatternIndexPreparing {
        prepared,
        total,
        detail: "rows of file text are still entering the trigram index".to_owned(),
    }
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
fn a_preparing_symbol_read_keeps_the_reason_and_clears_progress_warnings() {
    use rift_protocol::mcp_symbol::SymbolResult;
    use rift_protocol::symbol_read::SymbolUnavailableReason;
    let progress = local_preparation(2048, Some(3951));
    let mut unavailable = SymbolResult::Unavailable {
        fqdn: SymbolFqdn::parse("rift://symbol/local/~/rust/app/a#A")
            .expect("modeled local identity"),
        revision: None,
        reason: SymbolUnavailableReason::IndexPreparing,
        warnings: vec![ReadWarning::GlobalAccessDisabled, progress],
    };
    unavailable.log_warnings();
    let text = rendered(&unavailable);
    let first = text.lines().next();
    assert_eq!(
        first,
        Some("\tIndexing in progress, please try again in several seconds.")
    );
    let SymbolResult::Unavailable { warnings, .. } = unavailable else {
        unreachable!("the answer stays unavailable");
    };
    assert!(warnings.is_empty());
}

#[test]
fn a_preparing_search_renders_the_typed_outcome() {
    use rift_protocol::symbol_read::SymbolUnavailableReason;
    let reason = SymbolUnavailableReason::IndexPreparing;
    let mut unavailable = unavailable_search(reason, vec![local_preparation(17, None)]);
    unavailable.log_warnings();
    let text = rendered(&unavailable);
    assert_eq!(
        text,
        "Indexing in progress, please try again in several seconds.\n"
    );
}

#[test]
fn a_preparing_query_leaves_progress_in_the_logs() {
    use rift_protocol::query::QueryReadResult;
    use rift_protocol::symbol_read::SymbolUnavailableReason;
    let reason = SymbolUnavailableReason::IndexPreparing;
    let warnings = vec![
        local_preparation(9, Some(12)),
        pattern_preparation(12_000, 17_500),
    ];
    let answer = QueryReadResult::Unavailable(unavailable_search(reason, warnings));
    let mut output = super::QueryOutput::from(answer);
    output.log_warnings();
    let text = rendered(&output);
    let expected = "Indexing in progress, please try again in several seconds.\n";
    assert_eq!(text, expected);
}

#[test]
fn a_preparing_read_without_counts_still_says_indexing_is_in_progress() {
    use rift_protocol::symbol_read::SymbolUnavailableReason;
    let reason = SymbolUnavailableReason::IndexPreparing;
    let mut unavailable = unavailable_search(reason, vec![ReadWarning::GlobalAccessDisabled]);
    unavailable.log_warnings();
    assert_eq!(
        rendered(&unavailable),
        "Indexing in progress, please try again in several seconds.\n"
    );
}

#[test]
fn another_unavailable_reason_keeps_its_name_and_no_progress() {
    use rift_protocol::search_read::SearchUnavailable;
    use rift_protocol::symbol_read::SymbolUnavailableReason;
    let reason = SymbolUnavailableReason::InsufficientCoverage;
    let mut unavailable = unavailable_search(reason, vec![local_preparation(1, Some(2))]);
    unavailable.log_warnings();
    assert_eq!(
        rendered(&unavailable),
        "unavailable | InsufficientCoverage\n"
    );
    let SearchUnavailable::Unavailable { warnings, .. } = unavailable;
    assert!(
        warnings.is_empty(),
        "no progress warning survives: {warnings:?}"
    );
}

fn tree_revision() -> rift_protocol::revision::Revision {
    rift_protocol::revision::Revision::tree("0000000000000000.1").expect("tree revision")
}

const FLOW_CONFIG: &str = "rift://symbol/local/~/rust/example_project/config";

/// The symbol `name` of the example project's `config` module.
fn config_symbol(name: &str) -> SymbolFqdn {
    SymbolFqdn::parse(&format!("{FLOW_CONFIG}#{name}")).expect("a symbol of the example project")
}

#[test]
fn a_flow_leads_each_step_with_the_kind_of_its_edge() {
    let mut out = TextWriter::new(1 << 10);
    let hops = [
        (Some(EdgeKind::Calls), "rift://symbol/local/~/rust/app#run"),
        (
            Some(EdgeKind::HasType),
            "rift://symbol/local/~/rust/app#Config",
        ),
        (
            Some(EdgeKind::Extends),
            "rift://symbol/local/~/rust/app#Base",
        ),
        (
            Some(EdgeKind::Imports),
            "rift://symbol/local/~/rust/app/io#read",
        ),
        (None, "rift://symbol/local/~/rust/app/io#close"),
    ];
    super::flow::chain(
        &mut out,
        3,
        "rift://symbol/local/~/rust/app#main",
        hops.into_iter(),
    )
    .expect("flow renders");
    assert_eq!(
        out.finish().expect("flow text"),
        text(&[
            "flow 3 (5 hops):",
            "\trift://symbol/local/~/rust/app#main",
            "\t↳ [calls] rift://symbol/local/~/rust/app#run",
            "\t↳ [has_type] rift://symbol/local/~/rust/app#Config",
            "\t↳ [extends] rift://symbol/local/~/rust/app#Base",
            "\t↳ [imports] rift://symbol/local/~/rust/app/io#read",
            "\t↳ [edge] rift://symbol/local/~/rust/app/io#close",
        ])
    );
}

#[test]
fn flows_render_one_step_per_line_a_blank_line_between_two_flows() {
    use rift_protocol::mcp_flows::{Flow, FlowStep, FlowsResult};

    let step = |symbol: SymbolFqdn, kind: Option<EdgeKind>| FlowStep { symbol, kind };
    let from = config_symbol("load_default_config");
    let to = config_symbol("parse_config");
    let answer = FlowsResult {
        from: from.clone(),
        to: to.clone(),
        revision: Revision::commit(&"1f2080e4".repeat(5)).expect("a hex commit id"),
        flows: vec![
            Flow {
                steps: vec![
                    step(from.clone(), None),
                    step(to.clone(), Some(EdgeKind::Calls)),
                ],
            },
            Flow {
                steps: vec![
                    step(from, None),
                    step(config_symbol("load_config"), Some(EdgeKind::References)),
                    step(to, Some(EdgeKind::Calls)),
                ],
            },
        ],
        warnings: Vec::new(),
    };
    golden(
        &answer,
        &[
            "flow 1 (1 hop):",
            "\trift://symbol/local/~/rust/example_project/config#load_default_config",
            "\t↳ [calls] rift://symbol/local/~/rust/example_project/config#parse_config",
            "",
            "flow 2 (2 hops):",
            "\trift://symbol/local/~/rust/example_project/config#load_default_config",
            "\t↳ [references] rift://symbol/local/~/rust/example_project/config#load_config",
            "\t↳ [calls] rift://symbol/local/~/rust/example_project/config#parse_config",
            "commit 1f2080e4",
        ],
    );
}

#[test]
fn no_flow_names_the_requested_pair() {
    use rift_protocol::mcp_flows::FlowsResult;

    let answer = FlowsResult {
        from: config_symbol("load_default_config"),
        to: config_symbol("parse_config"),
        revision: tree_revision(),
        flows: Vec::new(),
        warnings: Vec::new(),
    };
    golden(
        &answer,
        &[
            "no flow from rift://symbol/local/~/rust/example_project/config#load_default_config \
             to rift://symbol/local/~/rust/example_project/config#parse_config",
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
