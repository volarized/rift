//! A fixture global API on a loopback port.
//!
//! It answers the stats, symbol, edge, source, search, and pattern endpoints
//! `rift-cloud-client` reads, and records every request it receives. Its collection holds
//! one package, [`COLLECTED`], whose `src/lib.rs` declares [`DECLARATIONS`]; a symbol
//! request answers the declaration it names, a syntax elements request that declaration's syntax
//! syntax elements, a search request the declarations its
//! identifiers match, and a pattern request the matches of its pattern in that file, so
//! each answer passes the client's own validation. The
//! collected release answers reads selected by importer context.
//!
//! The collection also holds [`PYTHON_STANDARD_LIBRARY`] and [`GREETING`], and names the declarations
//! [`NAMED_POSITIONS`] lists at a position in their files, as the declaration endpoint does
//! for the callees an outgoing walk meets.

#[path = "python_runtime.rs"]
pub(crate) mod python_runtime;
#[path = "rust_runtime.rs"]
pub(crate) mod rust_runtime;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rift_ranking::IdentifierMatchClass;
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle};

/// The package the fixture collection holds, as `manager`, `name`, and `version`.
pub(crate) const COLLECTED: (&str, &str, &str) = ("cargo", "demo", "1.0.0");

/// The source unit every collected declaration lives in.
pub(crate) const COLLECTED_UNIT: &str =
    "rift://source?namespace=cargo&package=demo&path=src/lib.rs";

/// The collected package's `src/lib.rs`.
const COLLECTED_SOURCE: &str = "pub fn helper_beacon() {}\npub fn beacon() {}\n";

/// The case-distinct declarations served by the identifier regression.
pub(crate) const CASE_SOURCE: &str = "pub fn SearchHit() {}\npub fn searchHit() {}\npub fn createProgram() {}\npub fn createprogram() {}\npub fn load_config() {}\npub fn Load_config() {}\npub fn Foo() {}\npub fn foo() {}\n";

/// The declarations in [`CASE_SOURCE`], in source order.
const CASE_DECLARATIONS: [&str; 8] = [
    "SearchHit",
    "searchHit",
    "createProgram",
    "createprogram",
    "load_config",
    "Load_config",
    "Foo",
    "foo",
];

/// The declarations [`COLLECTED_SOURCE`] carries, in source order.
pub(crate) const DECLARATIONS: [&str; 2] = ["helper_beacon", "beacon"];

/// The `page_limit_max` the fixture's capabilities advertise unless a test sets another.
pub(crate) const PAGE_LIMIT_ADVERTISED: u64 = 200;

/// The `dependency_entries_max` the fixture's capabilities advertise unless a test sets
/// another: the client's own bound.
const DEPENDENCY_ENTRIES_ADVERTISED: u64 = 20_000;

/// The `source_bytes_max` the fixture's capabilities advertise.
const SOURCE_BYTES_ADVERTISED: usize = 1_048_576;

/// The query the fixture answers with `beacon` matched inside its body: a word no
/// declaration name holds, so the hit claims the `unknown` class and `file_content`.
pub(crate) const BODY_MATCH_QUERY: &str = "handshake";

/// The prose query the fixture answers only in the broad phase, in full-text order.
pub(crate) const BROAD_BODY_MATCH_QUERY: &str = "network handshake";

/// The Python standard library release whose positions the collection answers.
pub(crate) const PYTHON_STANDARD_LIBRARY: (&str, &str, &str) =
    ("stdlib", "cpython", python_runtime::VERSION);

/// The `pypi` release a Python collection holds, whose `greeting/core.py` declares `greet`
/// on its first line.
pub(crate) const GREETING: (&str, &str, &str) = ("pypi", "greeting", "1.0.0");

pub(crate) const GREETING_SOURCE: &str =
    "def greet(name: str) -> str:\n    return name\n\n\ndef quiet() -> None:\n    return None\n";

/// The `greeting/model.py` of the `greeting` release: its first line declares a class.
pub(crate) const GREETING_MODEL_SOURCE: &str = "class Greeting:\n    pass\n";

/// One line of [`large_source`]: 257 bytes, with a two-byte character at bytes 15 and 16. The
/// 1 MiB one read answers is 16 bytes past a multiple of 257, so a read of that length from the
/// start of a line ends inside that character.
pub(crate) fn large_source_line() -> String {
    format!("abcdefghijklmno\u{e9}{}\n", "x".repeat(239))
}

/// The lines of [`large_source`].
pub(crate) const LARGE_SOURCE_LINES: usize = 6000;

/// A file larger than one read, which the sources endpoint holds at every path under
/// [`FixtureOptions::large_source`].
pub(crate) fn large_source() -> String {
    large_source_line().repeat(LARGE_SOURCE_LINES)
}

/// One declaration a Python collection names at a package position.
pub(crate) struct NamedPosition {
    /// The package, as `manager`, `name`, and `version`.
    pub(crate) package: (&'static str, &'static str, &'static str),
    /// The file below the package's root.
    pub(crate) path: &'static str,
    /// The line a position must fall on, or any line when absent.
    pub(crate) line: Option<i64>,
    /// The declaration's qualified name.
    pub(crate) qualified_name: &'static str,
    /// The declaration's kind, as the Python provider names it.
    pub(crate) kind: &'static str,
}

/// The declarations a Python collection names at package positions. Every other position
/// answers no declaration.
pub(crate) const NAMED_POSITIONS: [NamedPosition; 3] = [
    NamedPosition {
        package: PYTHON_STANDARD_LIBRARY,
        path: "builtins.pyi",
        line: None,
        qualified_name: "len",
        kind: "function",
    },
    NamedPosition {
        package: GREETING,
        path: "greeting/core.py",
        line: Some(0),
        qualified_name: "greet",
        kind: "function",
    },
    NamedPosition {
        package: GREETING,
        path: "greeting/model.py",
        line: Some(0),
        qualified_name: "Greeting",
        kind: "class",
    },
];

/// Largest request body the fixture reads.
const REQUEST_BODY_BYTES_MAX: usize = 4_194_304;

/// Compiled-size bound the fixture parses a pattern under.
const PATTERN_COMPILED_BYTES_MAX: usize = 1_048_576;

pub(crate) struct GlobalFixture {
    pub(crate) endpoint: String,
    state: FixtureState,
    task: JoinHandle<()>,
}

/// What the symbol and search endpoints answer.
#[derive(Clone, Copy)]
pub(crate) enum SymbolFixture {
    /// Hits whose symbol FQDNs name the unit they sit in.
    Valid,
    /// Declarations differing only in case, with their original source.
    CasePairs,
    /// Hits whose addresses name another language, which the client refuses.
    InvalidIdentity,
    /// The package named in the agent skill.
    Itoa,
}

impl SymbolFixture {
    fn package(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Itoa => ("cargo", "itoa", "1.0.15"),
            _ => COLLECTED,
        }
    }

    fn unit(self) -> &'static str {
        match self {
            Self::Itoa => "rift://source?namespace=cargo&package=itoa&path=src/lib.rs",
            _ => COLLECTED_UNIT,
        }
    }

    fn source(self) -> &'static str {
        match self {
            Self::Itoa => "pub fn Buffer() {}\n",
            Self::CasePairs => CASE_SOURCE,
            Self::Valid | Self::InvalidIdentity => COLLECTED_SOURCE,
        }
    }
}

/// Raw edge operations the fixture advertises.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EdgeFixture {
    /// The API advertises no raw edge operation.
    Unavailable,
    /// The API answers outgoing edges of a symbol.
    Outgoing,
    /// The API answers one edge of an installed Python target in each direction.
    InstalledPython,
    /// The API answers the edges of the Rust standard library function `read_to_string` in
    /// both directions, with the neighbors it holds declarations for.
    Library,
}

/// An answer the fixture holds before it sends it, and for how long.
#[derive(Clone, Copy)]
pub(crate) enum Hold {
    /// The stats endpoint's capability answer.
    Capabilities(Duration),
    /// The symbol, syntax elements, and search endpoints' answers.
    Read(Duration),
    /// The declarations endpoint's answer.
    Declarations(Duration),
    /// The symbol endpoint's answers after its first.
    LaterSymbols(Duration),
    /// The source endpoint's answers.
    Sources(Duration),
    /// The stats endpoint's capability answer, which every other request waits for, until
    /// [`GlobalFixture::release`].
    UntilRelease,
}

/// How the fixture answers, beyond the collection it holds.
#[derive(Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each switch selects one independent answer of the fixture"
)]
pub(crate) struct FixtureOptions {
    /// Whether reads answer from the empty collection.
    pub(crate) empty: bool,
    /// The total the first pattern page reports, without constructing later pages.
    pub(crate) pattern_total: Option<u64>,
    /// A pattern whose response reports a changed analyzer revision.
    pub(crate) changed_pattern: Option<&'static str>,
    /// What the symbol and search endpoints answer.
    pub(crate) symbol: SymbolFixture,
    /// The named symbol whose exact read the fixture refuses.
    pub(crate) refused_symbol: Option<&'static NamedPosition>,
    /// The typed failure returned by the flows endpoint.
    pub(crate) flows_unavailable: Option<rift_protocol::symbol_read::SymbolUnavailableReason>,
    /// The answer the fixture holds before it sends it, and for how long.
    pub(crate) hold: Option<Hold>,
    /// The `page_limit_max` the capabilities advertise.
    pub(crate) page_limit_max: u64,
    /// The `dependency_entries_max` the capabilities advertise.
    pub(crate) dependency_entries_max: u64,
    /// Whether the precise search page stops after a publication change: it answers its
    /// declarations with a `publication_changed` warning.
    pub(crate) publication_changed: bool,
    /// The features the capabilities leave out of `supported_features`. Without both
    /// documentation features they carry no `documentation_revision` either.
    pub(crate) withheld_features: &'static [&'static str],
    /// Raw edge operations the fixture advertises.
    pub(crate) edges: EdgeFixture,
    /// Maximum seeds accepted in one edge request.
    pub(crate) edge_ids_max: u64,
    /// The status of the problem the stats endpoint answers.
    pub(crate) capabilities_problem: Option<StatusCode>,
    /// Whether symbol reads of Rust standard library addresses answer one declaration at the
    /// asked release, in `core` where the address names `std`.
    pub(crate) rust_standard_library: bool,
    /// The line of the declaration a standard library read answers, in the `std` file the
    /// address names instead of `core`; without it the answer has no line, in `core`.
    pub(crate) standard_declaration_line: Option<u64>,
    /// The status of the problem the symbol endpoint answers to a Rust standard library read.
    pub(crate) standard_library_problem: Option<StatusCode>,
    /// Whether the symbols, edges and sources endpoints answer the `std` and `core` addresses
    /// of the Rust standard library slice that rust-src computes, at their rust-src lines.
    pub(crate) computed_standard_library: bool,
    /// Whether the sources endpoint answers the bytes of [`large_source`] at every path.
    pub(crate) large_source: bool,
    /// Answers every request with this status.
    pub(crate) problem: Option<StatusCode>,
}

impl Default for FixtureOptions {
    fn default() -> Self {
        Self {
            empty: false,
            pattern_total: None,
            changed_pattern: None,
            symbol: SymbolFixture::Valid,
            refused_symbol: None,
            flows_unavailable: None,
            hold: None,
            page_limit_max: PAGE_LIMIT_ADVERTISED,
            dependency_entries_max: DEPENDENCY_ENTRIES_ADVERTISED,
            publication_changed: false,
            withheld_features: &[],
            edges: EdgeFixture::Unavailable,
            edge_ids_max: 16,
            capabilities_problem: None,
            rust_standard_library: false,
            standard_declaration_line: None,
            standard_library_problem: None,
            computed_standard_library: false,
            large_source: false,
            problem: None,
        }
    }
}

#[derive(Clone)]
struct FixtureState {
    options: FixtureOptions,
    requests: Arc<Mutex<Vec<ObservedRequest>>>,
    /// Whether the test let the answers go that wait for it.
    released: Arc<tokio::sync::watch::Sender<bool>>,
    view: Value,
    slice: Option<&'static rust_runtime::Slice>,
}

impl FixtureState {
    fn response(&self, mut value: Value) -> Response {
        if let Some(view) = value.get_mut("view") {
            view.clone_from(&self.view);
        }
        if let Some(results) = value.get_mut("results").and_then(Value::as_array_mut) {
            for result in results {
                if let Some(view) = result.get_mut("view") {
                    view.clone_from(&self.view);
                }
            }
        }
        if (value.get("symbols").is_some()
            || value.get("results").is_some()
            || value.get("contents").is_some()
            || value.get("outcome").is_some())
            && let Some(fields) = value.as_object_mut()
        {
            fields
                .entry("analyzer_revision")
                .or_insert(json!("analyzer-v1"));
            fields
                .entry("corpus_revision")
                .or_insert(json!("corpus-v1"));
        }
        json_response(&value)
    }
}

impl FixtureState {
    /// Waits out the capabilities hold.
    async fn hold_capabilities(&self) {
        match self.options.hold {
            Some(Hold::Capabilities(delay)) => tokio::time::sleep(delay).await,
            Some(Hold::UntilRelease) => {
                let mut released = self.released.subscribe();
                let _ = released.wait_for(|released| *released).await;
            }
            _ => {}
        }
    }

    /// Waits out the read hold, when the fixture holds symbol, syntax elements, and search answers.
    async fn hold_read(&self) {
        if let Some(Hold::Read(delay)) = self.options.hold {
            tokio::time::sleep(delay).await;
        }
    }

    /// Waits out the hold of the symbol answers after the first.
    async fn hold_later_symbols(&self) {
        let Some(Hold::LaterSymbols(delay)) = self.options.hold else {
            return;
        };
        let asked = self
            .requests
            .lock()
            .await
            .iter()
            .filter(|request| request.path().ends_with("/symbols"))
            .count();
        if asked > 1 {
            tokio::time::sleep(delay).await;
        }
    }

    /// Waits out the source hold.
    async fn hold_sources(&self) {
        if let Some(Hold::Sources(delay)) = self.options.hold {
            tokio::time::sleep(delay).await;
        }
    }

    /// Waits out the declarations hold, when the fixture holds declaration answers.
    async fn hold_declarations(&self) {
        if let Some(Hold::Declarations(delay)) = self.options.hold {
            tokio::time::sleep(delay).await;
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ObservedRequest {
    pub(crate) telemetry_disabled: bool,
    pub(crate) uri: String,
    pub(crate) body: Option<Value>,
}

impl ObservedRequest {
    /// The request path without its query.
    pub(crate) fn path(&self) -> &str {
        self.uri.split('?').next().unwrap_or_default()
    }
}

impl GlobalFixture {
    pub(crate) async fn start(symbol: SymbolFixture) -> Result<Self, std::io::Error> {
        Self::start_with(FixtureOptions {
            symbol,
            ..FixtureOptions::default()
        })
        .await
    }

    /// Starts the fixture, holding the answers `hold` names before it sends them.
    pub(crate) async fn start_holding(
        symbol: SymbolFixture,
        hold: Option<Hold>,
    ) -> Result<Self, std::io::Error> {
        Self::start_with(FixtureOptions {
            symbol,
            hold,
            ..FixtureOptions::default()
        })
        .await
    }

    pub(crate) async fn start_with(options: FixtureOptions) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let expires = std::time::SystemTime::now()
            .checked_add(Duration::from_mins(15))
            .expect("fixture view expiry fits the clock bound");
        let view = json!({
            "id": "remote.1",
            "expires_at": jiff::Timestamp::try_from(expires)
                .expect("fixture view expiry fits the timestamp bound")
                .to_string(),
        });
        let state = FixtureState {
            options,
            requests: Arc::new(Mutex::new(Vec::new())),
            released: Arc::new(tokio::sync::watch::Sender::new(false)),
            view,
            slice: options
                .computed_standard_library
                .then(rust_runtime::computed),
        };
        let app = Router::new()
            .fallback(global_handler)
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            endpoint: format!("http://{address}/rift/rest"),
            state,
            task,
        })
    }

    pub(crate) async fn requests(&self) -> Vec<ObservedRequest> {
        self.state.requests.lock().await.clone()
    }

    /// Lets the answers go that [`Hold::UntilRelease`] holds, and every later one.
    pub(crate) fn release(&self) {
        self.state.released.send_replace(true);
    }
}

impl Drop for GlobalFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The `page` and `max_results` a request's query names, `1` and `10` when it names none.
fn page_selection(query: Option<&str>) -> (u64, u64) {
    let number = |field: &str, default: u64| {
        query
            .and_then(|query| {
                query
                    .split('&')
                    .find_map(|member| member.strip_prefix(field))
            })
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(default)
    };
    (number("page=", 1), number("max_results=", 10))
}

async fn global_handler(
    State(state): State<FixtureState>,
    request: axum::http::Request<Body>,
) -> Response {
    let telemetry_disabled = request
        .headers()
        .get("dnt")
        .is_some_and(|value| value == "1");
    let uri = request.uri().to_string();
    let path = request.uri().path().to_owned();
    let (page_number, max_results) = page_selection(request.uri().query());
    let Ok(bytes) = to_bytes(request.into_body(), REQUEST_BODY_BYTES_MAX).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let body = if bytes.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(body) => Some(body),
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        }
    };
    state.requests.lock().await.push(ObservedRequest {
        telemetry_disabled,
        uri,
        body: body.clone(),
    });
    let body = body.unwrap_or(Value::Null);
    let options = state.options;
    if let Some(status) = options.problem {
        return problem_response(status);
    }
    if options.empty {
        return empty_response(&state, &path, &body, page_number, max_results);
    }
    if path.ends_with("/stats") {
        state.hold_capabilities().await;
        if let Some(status) = options.capabilities_problem {
            return problem_response(status);
        }
        return json_response(&json!({"namespaces": [], "capabilities": capabilities(&options)}));
    }
    if let Some(answer) = computed_answer(&state, &path, &body) {
        state.hold_read().await;
        return state.response(answer);
    }
    if path.ends_with("/sources") && body.get("positions").is_some() {
        state.hold_declarations().await;
        return state.response(declarations(&body));
    }
    if path.ends_with("/edges") {
        return edge_response(&state, &body).await;
    }
    if path.ends_with("/flows") && options.edges == EdgeFixture::InstalledPython {
        return json_response(&json!({
            "from": body["from"], "to": body["to"], "flows": [],
            "total": 0, "page": 1, "pages": 0
        }));
    }
    if path.ends_with("/flows")
        && let Some(reason) = options.flows_unavailable
    {
        return flows_unavailable_response(&body, reason);
    }
    if path.ends_with("/search") && body.get("pattern").is_some() {
        return pattern_response(&state, &body, page_number, max_results);
    }
    if path.ends_with("/search") {
        state.hold_read().await;
        let mut page = search_page(options.symbol, &body, options.publication_changed);
        page = numbered_result(page, "items", page_number, max_results);
        return state.response(page);
    }
    if path.ends_with("/symbols") {
        state.hold_read().await;
        state.hold_later_symbols().await;
        if options.rust_standard_library
            && (!matches!(options.symbol, SymbolFixture::Itoa)
                || body["revision"]
                    .as_str()
                    .is_some_and(|revision| revision.starts_with("pkg:stdlib/")))
        {
            return standard_library_response(&state, &body);
        }
        if options.refused_symbol.is_some_and(|named| {
            let id = named_address(named);
            requested_ids(&body["fqdn"]).as_slice() == [id]
        }) {
            return problem_response(StatusCode::BAD_REQUEST);
        }
        return symbols_response(&state, options.symbol, options.refused_symbol, &body);
    }
    if path.ends_with("/sources") {
        state.hold_read().await;
        state.hold_sources().await;
        if options.large_source {
            return large_source_response(&state, &body);
        }
        return sources_response(&state, options.symbol, &body);
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn edge_response(state: &FixtureState, body: &Value) -> Response {
    state.hold_read().await;
    match state.options.edges {
        EdgeFixture::Outgoing => state.response(symbol_edges(body)),
        EdgeFixture::InstalledPython => state.response(installed_python_edges(body)),
        EdgeFixture::Library => state.response(library_edges(body)),
        EdgeFixture::Unavailable => problem_response(StatusCode::NOT_FOUND),
    }
}

/// One page of a pattern search, under another analyzer revision for the changed pattern.
fn pattern_response(
    state: &FixtureState,
    body: &Value,
    page_number: u64,
    max_results: u64,
) -> Response {
    let Some(mut page) = pattern_page(body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let changed = state.options.changed_pattern;
    if changed.is_some_and(|pattern| body["pattern"] == pattern) {
        page["analyzer_revision"] = json!("analyzer-v2");
    }
    let mut page = numbered_result(page, "items", page_number, max_results);
    if page_number == 1
        && let Some(total) = state.options.pattern_total
    {
        page["pagination"] = json!(rift_protocol::read::Pagination::new(
            page_number,
            max_results,
            total
        ));
    }
    state.response(page)
}

/// The typed failure the flows endpoint answers for `body`.
fn flows_unavailable_response(
    body: &Value,
    reason: rift_protocol::symbol_read::SymbolUnavailableReason,
) -> Response {
    // The global client sends a read context. The refusal echoes the endpoints.
    let answer = rift_protocol::mcp_flows::FlowsToolResult::Unavailable {
        context: None,
        from: serde_json::from_value(body["from"].clone()).expect("flow start"),
        to: serde_json::from_value(body["to"].clone()).expect("flow end"),
        reason,
        warnings: Vec::new(),
    };
    json_response(&serde_json::to_value(answer).expect("flow failure"))
}

/// The answer the computed standard library slice gives to `body` at `path`, when the request
/// names the slice's addresses or files.
fn computed_answer(state: &FixtureState, path: &str, body: &Value) -> Option<Value> {
    let slice = state.slice?;
    let names_slice = || {
        requested_ids(&body["fqdn"])
            .iter()
            .all(rust_runtime::Slice::names)
    };
    if path.ends_with("/sources") {
        slice.sources_answer(body)
    } else if path.ends_with("/edges") && names_slice() {
        Some(slice.edges_answer(body))
    } else if path.ends_with("/symbols") && names_slice() {
        Some(slice.symbols_answer(body))
    } else {
        None
    }
}

fn standard_library_response(state: &FixtureState, body: &Value) -> Response {
    state.options.standard_library_problem.map_or_else(
        || {
            state.response(rust_standard_symbols(
                body,
                state.options.standard_declaration_line,
            ))
        },
        problem_response,
    )
}

fn json_response(value: &Value) -> Response {
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

/// An RFC 9457 problem answering `status`, as the global API sends one.
fn problem_response(status: StatusCode) -> Response {
    let problem = json!({
        "type": "about:blank",
        "title": status.canonical_reason().unwrap_or_default(),
        "status": status.as_u16(),
        "detail": "the fixture answers this status"
    });
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/problem+json")],
        problem.to_string(),
    )
        .into_response()
}

/// Applies the requested page bound to the case regression's already ranked declarations.
/// The capabilities the fixture advertises under `options`, every feature it serves but
/// the withheld ones.
fn capabilities(options: &FixtureOptions) -> Value {
    let withheld = options.withheld_features;
    let features: Vec<&str> = [
        "search",
        "symbols",
        "documentation_search",
        "symbol_documentation",
        "patterns",
        "declarations",
        "sources",
    ]
    .into_iter()
    .chain(
        (options.edges != EdgeFixture::Unavailable || options.computed_standard_library)
            .then_some("edges"),
    )
    .chain(
        (options.flows_unavailable.is_some() || options.edges == EdgeFixture::InstalledPython)
            .then_some("flows"),
    )
    .filter(|feature| !withheld.contains(feature))
    .collect();
    let mut advertised = json!({
        "supported_package_managers": ["cargo"],
        "edge_features": [],
        "supported_features": features,
        "analyzer_revision": "analyzer-v1",
        "corpus_revision": "corpus-v1",
        "documentation_revision": "0000000000000001.1",
        "required_search_fields": [
            "name", "qualified_name", "documentation", "signature"
        ],
        "bounds": {
            "request_body_bytes_max": 4_194_304,
            "response_body_bytes_max": 33_554_432,
            "dependency_entries_max": options.dependency_entries_max,
            "query_bytes_max": 4096,
            "query_terms_max": 32,
            "query_term_bytes_max": 256,
            "identifiers_max": 16,
            "identifier_bytes_max": 4096,
            "packages_max": 20000,
            "page_limit_min": 1,
            "page_limit_max": options.page_limit_max,
            "page_limit_default": options.page_limit_max.min(10),
            "warnings_max": 32,
            "source_bytes_max": SOURCE_BYTES_ADVERTISED
        }
    });
    let documented = ["documentation_search", "symbol_documentation"]
        .iter()
        .any(|feature| !withheld.contains(feature));
    if !documented && let Some(fields) = advertised.as_object_mut() {
        fields.remove("documentation_revision");
    }
    let directions: &[&str] = match options.edges {
        EdgeFixture::Unavailable if options.computed_standard_library => &["in", "out"],
        EdgeFixture::Unavailable => &[],
        EdgeFixture::Outgoing => &["out"],
        EdgeFixture::InstalledPython | EdgeFixture::Library => &["in", "out"],
    };
    if !directions.is_empty() {
        let kinds = if options.computed_standard_library {
            json!(["contains", "calls", "has_type", "references"])
        } else if options.edges == EdgeFixture::Library {
            json!(["contains", "calls", "has_type"])
        } else if options.edges == EdgeFixture::InstalledPython {
            json!(["references"])
        } else {
            json!(["contains"])
        };
        advertised["edge_features"] = json!(
            directions
                .iter()
                .map(|direction| json!({
                    "direction": direction, "kinds": kinds,
                    "bounds": {
                        "max_ids": options.edge_ids_max, "max_kinds": 16, "max_edges": 100,
                        "max_occurrences": 100, "max_symbols": 100, "max_sources": 100
                    }
                }))
                .collect::<Vec<_>>()
        );
    }
    advertised
}

/// The IDs `selection` names, one or a list.
fn requested_ids(selection: &Value) -> Vec<Value> {
    selection
        .as_array()
        .cloned()
        .unwrap_or_else(|| vec![selection.clone()])
}

/// One group per requested subject, each with one `contains` edge to `helper_beacon` that
/// occurs in the subject's collected declaration.
/// The place of each standard library declaration the fixture holds: its file and the line
/// where it begins.
const LIBRARY_PLACES: [(&str, &str, u64); 4] = [
    ("rift://symbol/rust/core/fs", "core/src/lib.rs", 628),
    (
        "rift://symbol/rust/core/fs#read_to_string",
        "core/src/fs.rs",
        382,
    ),
    (
        "rift://symbol/rust/core/fs#read_to_string/inner",
        "core/src/fs.rs",
        383,
    ),
    (
        "rift://symbol/rust/core/path#Path",
        "core/src/path.rs",
        2356,
    ),
];

/// The hand-written declaration of `read_to_string` and its inner function, as the global
/// index holds the bytes of the release.
const LIBRARY_PREVIEW: &str = "pub fn read_to_string<P: AsRef<Path>>(path: P) -> io::Result<String> {\n    fn inner(path: &Path) -> io::Result<String> {\n        let mut file = File::open(path)?;";

/// The documentation of `read_to_string` in the release.
const LIBRARY_DOCUMENTATION: &str = "Reads the entire contents of a file into a string.";

fn library_source(path: &str) -> String {
    format!("rift://source?namespace=stdlib&runtime=rust&revision=1.98.1&path={path}#100-200")
}

/// The edges of `read_to_string` in the standard library: the module that contains it, and
/// the function it contains and calls and the type it names.
fn library_edges(request: &Value) -> Value {
    let function = "rift://symbol/rust/core/fs#read_to_string";
    let directions = request["direction"]
        .as_str()
        .map_or_else(|| vec!["in", "out"], |direction| vec![direction]);
    let symbols = requested_ids(&request["fqdn"])
        .into_iter()
        .map(|asked| {
            let at = library_source("core/src/fs.rs");
            let edge = |from: &str, from_symbol: Option<&str>, to: &str, kind: &str| {
                let mut edge = json!({
                    "from": from, "to": to, "kind": kind, "kinds": [kind],
                    "entries": [{"range": {"start": 10, "end": 20}, "line": 383, "derivation": "resolution"}],
                });
                if let Some(owner) = from_symbol {
                    edge["from_symbol"] = json!(owner);
                }
                edge
            };
            let mut edges = Vec::new();
            if directions.contains(&"in") {
                edges.push(edge(
                    &library_source("core/src/lib.rs"),
                    Some("rift://symbol/rust/core/fs"),
                    function,
                    "contains",
                ));
            }
            if directions.contains(&"out") {
                for (to, kind) in [
                    (
                        "rift://symbol/rust/core/fs#read_to_string/inner",
                        "contains",
                    ),
                    ("rift://symbol/rust/core/fs#read_to_string/inner", "calls"),
                    ("rift://symbol/rust/core/path#Path", "has_type"),
                ] {
                    edges.push(edge(&at, None, to, kind));
                }
            }
            let candidates = if asked == json!(function) {
                vec![json!({"sources": [at], "edges": edges})]
            } else {
                Vec::new()
            };
            let pagination =
                rift_protocol::read::Pagination::new(1, 10_000, candidates.len() as u64);
            json!({"fqdn": asked, "candidates": candidates, "pagination": pagination})
        })
        .collect::<Vec<_>>();
    json!({"revision": request["revision"], "symbols": symbols,
        "analyzer_revision": "analyzer-v1", "corpus_revision": "corpus-v1"})
}

fn symbol_edges(request: &Value) -> Value {
    let target = "rift://symbol/rust/demo#helper_beacon";
    let symbols=requested_ids(&request["fqdn"]).into_iter().map(|seed| {
        let found=DECLARATIONS.iter().find(|name| json!(format!("rift://symbol/rust/demo#{name}")) == seed);
        let candidates=found.map(|name| {
            let hit=collected_hit(SymbolFixture::Valid,name,false);
            let range:rift_protocol::read::TextRange=serde_json::from_value(hit["range"].clone()).expect("range");
            let selected=syntax_fixture(SymbolFixture::Valid,&json!({"fqdn":collected_identity(SymbolFixture::Valid,name)})).expect("selected source");
            let span=serde_json::from_value(selected["declarations"][0]["span"].clone()).expect("contribution");
            let state=rift_protocol::revision::Revision::parse("pkg:cargo/demo@1.0.0").expect("revision");
            let origin=serde_json::from_value(selected["origin"].clone()).expect("origin");
            let at=rift_protocol::source_bytes::selected_source_address(&span,&state,Some(&origin)).expect("source").to_string();
            let mut edge=json!({"from":at,"to":target,"kind":"contains","kinds":["contains"],"entries":[{"range":range,"derivation":"resolution"}]});
            if request.pointer("/include/providers").and_then(Value::as_bool)==Some(true){edge["providers"]=json!(["static"]);}
            vec![json!({"sources":[at],"edges":[edge]})]
        }).unwrap_or_default();
        let page=request["page"].as_u64().unwrap_or(1);let max=request["max_results"].as_u64().unwrap_or(10);
        let pagination=rift_protocol::read::Pagination::new(page,max,candidates.len() as u64);
        json!({"fqdn":seed,"candidates":candidates,"pagination":pagination})
    }).collect::<Vec<_>>();
    json!({"revision":"pkg:cargo/demo@1.0.0","symbols":symbols,"analyzer_revision":"analyzer-v1","corpus_revision":"corpus-v1"})
}

fn package_value((manager, name, version): (&str, &str, &str)) -> Value {
    let registry = match manager {
        "cargo" => Some("crates.io"),
        "pypi" => Some("pypi.org"),
        _ => None,
    };
    json!({"manager": manager, "registry": registry, "name": name, "version": version})
}

pub(crate) fn named_owner(named: &NamedPosition) -> rift_protocol::identity::SymbolNamespace {
    use rift_protocol::identity::SymbolNamespace;
    let (manager, name, _) = named.package;
    if manager == "stdlib" {
        SymbolNamespace::Runtime {
            runtime: name.to_owned(),
        }
    } else {
        SymbolNamespace::Package {
            manager: manager.to_owned(),
            registry: "pypi.org".to_owned(),
            name: name.to_owned(),
        }
    }
}

/// The release revision of the package or runtime a named position sits in.
pub(crate) fn named_release(named: &NamedPosition) -> String {
    rift_protocol::revision::Revision::release(&named_owner(named), named.package.2)
        .expect("fixture release")
        .to_string()
}

pub(crate) fn named_unit(named: &NamedPosition) -> String {
    rift_core::SourceUnitId::for_owner(named_owner(named), named.path)
        .expect("fixture released owner and original source path")
        .to_string()
}

pub(crate) fn named_identity(named: &NamedPosition) -> String {
    use rift_protocol::identity::SymbolAddress;
    let namespace = named
        .path
        .trim_end_matches(".py")
        .trim_end_matches(".pyi")
        .split('/')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let declarations = named.qualified_name.split('.').map(str::to_owned).collect();
    SymbolAddress::new(
        &rift_protocol::read::Language::from_identity_segment("python")
            .expect("fixture language is supported"),
        &rift_protocol::identity::SymbolPath::declaration(namespace, declarations),
    )
    .expect("fixture logical declaration")
    .as_str()
    .to_owned()
}

/// Whole collected file selected for a fixture position.
pub(crate) fn named_source(named: &NamedPosition) -> rift_protocol::identity::SourceAddress {
    let span = rift_protocol::read::SourceUnitSpan {
        unit: rift_protocol::read::SourceAddress::parse(&named_unit(named)).expect("internal unit"),
        range: rift_protocol::read::TextRange { start: 0, end: 0 },
    };
    let revision =
        rift_protocol::revision::Revision::parse(&named_release(named)).expect("release");
    let origin = release_origin(&json!(named_release(named)))
        .map(|origin| serde_json::from_value(origin).expect("origin"));
    rift_protocol::source_bytes::selected_source_address(&span, &revision, origin.as_ref())
        .expect("selected source")
        .without_range()
}

/// The declaration answer for `request`: each position [`NAMED_POSITIONS`] lists names its
/// declaration, by the identity package analysis mints, and its kind; every other position
/// names neither.
fn declarations(request: &Value) -> Value {
    let results: Vec<Value> = request["positions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|position| {
            let named = NAMED_POSITIONS.iter().find(|named| {
                position["unit"] == json!(named_source(named))
                    && named.line.is_none_or(|line| position["line"] == line)
            });
            match named {
                Some(named) => {
                    let id = named_identity(named);
                    let identity = rift_protocol::identity::SymbolAddress::parse(&id)
                        .expect("internal identity");
                    let logical = rift_protocol::identity::SymbolAddress::new(
                        &identity.language(),
                        &identity.path(),
                    )
                    .expect("logical address");
                    let syntax = syntax_fixture(SymbolFixture::Valid, &json!({"fqdn":id}))
                        .expect("declaration syntax");
                    let span: rift_protocol::read::SourceUnitSpan =
                        serde_json::from_value(syntax["declarations"][0]["span"].clone())
                            .expect("declaration span");
                    let target = named_source(named)
                        .with_range(span.range)
                        .expect("target source");
                    let answer = json!({
                        "outcome": "found", "position": position,
                        "fqdn": logical, "kind": named.kind, "target_source": target
                    });
                    answer
                }
                None => json!({"outcome": "missing", "position": position}),
            }
        })
        .collect();
    json!({"results": results})
}

/// One page of `items` and `warnings`, with the revision fields every page carries.
fn page(items: &[Value], warnings: &Value) -> Value {
    json!({
        "items": items,
        "warnings": warnings,
        "analyzer_revision": "analyzer-v1",
        "corpus_revision": "corpus-v1",
        "documentation_revision": "0000000000000001.1",
        "view": {
            "fqdn": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "expires_at": "2099-10-10T10:05:00Z"
        }
    })
}

fn named_address(named: &NamedPosition) -> Value {
    json!(
        rift_protocol::identity::SymbolAddress::parse(&named_identity(named))
            .expect("fixture identity")
    )
}

/// One function declaration in `core` for each requested `std` address, at the asked release;
/// with a `line`, the declaration is instead in the `std` file the address names, at that line.
fn rust_standard_symbols(body: &Value, line: Option<u64>) -> Value {
    let documented = body["include"]
        .as_array()
        .is_some_and(|include| include.contains(&json!("documentation")));
    let documentation = if documented {
        json!([{"format": "markdown", "text": LIBRARY_DOCUMENTATION}])
    } else {
        json!([])
    };
    let symbols = requested_ids(&body["fqdn"])
        .into_iter()
        .map(|asked| {
            let defined = asked.as_str().map(|address| match line {
                Some(_) => address.to_owned(),
                None => address.replacen("/rust/std/", "/rust/core/", 1),
            });
            let place = LIBRARY_PLACES
                .iter()
                .find(|(address, _, _)| defined.as_deref() == Some(*address));
            let (path, place_line) = match line {
                Some(line) => ("std/src/fs.rs", Some(line)),
                None => (
                    place.map_or("core/src/fs.rs", |(_, path, _)| path),
                    place.map(|(_, _, line)| *line),
                ),
            };
            json!({
                "fqdn": asked,
                "candidates": [{
                    "symbol": {"fqdn": defined, "name": "read_to_string", "kind": "function"},
                    "binding": {"ordinal": "0"},
                    "sources": [{
                        "uri": library_source(path),
                        "line": place_line,
                        "language": "rust",
                        "origin": {
                            "location": "stdlib",
                            "runtime": {"runtime": "rust", "version": "1.98.1"},
                            "source_kind": "authored"
                        },
                        "visibility": "pub",
                        "documentation": documentation,
                        "preview": LIBRARY_PREVIEW,
                        "lines": 3,
                    }],
                }],
                "pagination": {"page": 1, "pages": 1, "max_results": body["max_results"], "total": 1},
            })
        })
        .collect::<Vec<_>>();
    json!({"revision": body["revision"], "symbols": symbols})
}

fn symbols_response(
    state: &FixtureState,
    fixture: SymbolFixture,
    refused: Option<&NamedPosition>,
    body: &Value,
) -> Response {
    use rift_protocol::identity::SymbolAddress;
    let mut revision = body["revision"].as_str().map(str::to_owned);
    if refused.is_some_and(|named| {
        requested_ids(&body["fqdn"])
            .iter()
            .any(|logical| named_address(named) == *logical)
    }) {
        return (StatusCode::SERVICE_UNAVAILABLE, [("content-type", "application/problem+json")],
            json!({"type":"about:blank","title":"Service unavailable","detail":"read failed","status":503,"code":"rift.server.read_unavailable"}).to_string()).into_response();
    }
    let entries=requested_ids(&body["fqdn"]).into_iter().map(|logical| {
        let internal=fixture_declarations(fixture).iter().map(|name|collected_identity(fixture,name)).chain(NAMED_POSITIONS.iter().map(named_identity)).find(|id| {
            SymbolAddress::parse(id).ok().and_then(|id|SymbolAddress::new(&id.language(),&id.path()).ok()).is_some_and(|id|json!(id)==logical)
        });
        let candidates=internal.map(|id| {
            let request=json!({"fqdn":id});let symbol=symbol_metadata(fixture,&id);
            revision=Some(release_revision(&id).as_str().expect("release").to_owned());
            let selected=syntax_fixture(fixture,&request).expect("source fixture");
            let origin:Option<rift_protocol::identity::ReleaseOrigin>=selected.get("origin").cloned().map(serde_json::from_value).transpose().expect("origin");
            let state=rift_protocol::revision::Revision::parse(revision.as_deref().expect("revision")).expect("revision");
            let sources=selected["declarations"].as_array().expect("declarations").iter().map(|entry| {
                let span=serde_json::from_value(entry["span"].clone()).expect("span");
                let uri=rift_protocol::source_bytes::selected_source_address(&span,&state,origin.as_ref()).expect("source");
                json!({"uri":uri,"language":symbol["language"],"origin":symbol["origin"]})
            }).collect::<Vec<_>>();
            let mut selected=json!({"fqdn":logical,"name":symbol["name"],"kind":symbol["kind"]});
            if symbol["kind"] == "class" {
                selected["kinds"]=json!(["type"]);
            }
            vec![json!({"symbol":selected,"sources":sources})]
        }).unwrap_or_default();
        let page=body["page"].as_u64().unwrap_or(1);let max=body["max_results"].as_u64().unwrap_or(10);let pagination=rift_protocol::read::Pagination::new(page,max,candidates.len() as u64);let candidates=candidates.into_iter().skip(pagination.offset()).take(usize::try_from(max).expect("fixture page size fits usize")).collect::<Vec<_>>();
        json!({"fqdn":logical,"candidates":candidates,"pagination":pagination})
    }).collect::<Vec<_>>();
    state.response(json!({"revision":revision.unwrap_or_else(||"pkg:cargo/demo@1.0.0".into()),"symbols":entries}))
}

/// Metadata of an established package or runtime declaration.
fn symbol_metadata(fixture: SymbolFixture, id: &str) -> Value {
    if id == named_identity(&NAMED_POSITIONS[0]) {
        return json!({"language":"python", "name":"len", "kind":"function",
            "origin":{"location":"stdlib", "source_kind":"authored",
                "runtime":{"runtime":PYTHON_STANDARD_LIBRARY.1,"version":PYTHON_STANDARD_LIBRARY.2}}});
    }
    if id == named_identity(&NAMED_POSITIONS[1]) {
        return json!({"language":"python", "name":"greet", "kind":"function",
            "origin":{"location":"dependency","source_kind":"authored","package":package_value(GREETING)}});
    }
    if id == named_identity(&NAMED_POSITIONS[2]) {
        return json!({"language":"python", "name":"Greeting", "kind":"class",
            "origin":{"location":"dependency","source_kind":"authored","package":package_value(GREETING)}});
    }
    let declaration = fixture_declarations(fixture)
        .iter()
        .copied()
        .find(|name| collected_identity(fixture, name) == id)
        .expect("established fixture identity");
    collected_hit(fixture, declaration, false)["symbol"].clone()
}

/// The release revision the global API answers a package or runtime symbol `fqdn` at: the one
/// release the fixture collected of its owner.
fn release_revision(id: &str) -> Value {
    let (manager, name, version) = if id == collected_identity(SymbolFixture::Itoa, "Buffer") {
        SymbolFixture::Itoa.package()
    } else {
        COLLECTED
    };
    let (owner, version) = NAMED_POSITIONS
        .iter()
        .find(|named| named_identity(named) == id)
        .map_or_else(
            || {
                (
                    rift_protocol::identity::SymbolNamespace::Package {
                        manager: manager.to_owned(),
                        registry: "crates.io".to_owned(),
                        name: name.to_owned(),
                    },
                    version,
                )
            },
            |named| (named_owner(named), named.package.2),
        );
    let release = rift_protocol::revision::Revision::release(&owner, version).ok();
    json!(
        release
            .map(|revision| revision.to_string())
            .unwrap_or_default()
    )
}

/// Source bytes and syntax selected by the request's exact address.
fn source_fixture_text(id: &str, fixture: SymbolFixture) -> String {
    if id == named_identity(&NAMED_POSITIONS[0]) {
        python_runtime::builtins()
    } else if id == named_identity(&NAMED_POSITIONS[1]) {
        GREETING_SOURCE.to_owned()
    } else if id == named_identity(&NAMED_POSITIONS[2]) {
        GREETING_MODEL_SOURCE.to_owned()
    } else {
        fixture.source().to_owned()
    }
}

fn source_fixture_range(
    uri: &rift_protocol::identity::SourceAddress,
    length: usize,
) -> Option<(usize, usize)> {
    match uri.range() {
        None => Some((0, length)),
        Some(range) => Some((
            usize::try_from(range.start).ok()?,
            usize::try_from(range.end).ok()?,
        )),
    }
}

/// The bytes of [`large_source`] that `body` selects, as base64 when they are no text on their
/// own, or the refusal of a selection over the advertised `source_bytes_max`.
fn large_source_response(state: &FixtureState, body: &Value) -> Response {
    use rift_protocol::identity::SourceAddress;
    let source = large_source();
    let Some((uri, bytes)) = body["uri"]
        .as_str()
        .and_then(|value| SourceAddress::parse(value).ok())
        .and_then(|uri| {
            let (start, end) = source_fixture_range(&uri, source.len())?;
            Some((uri, source.as_bytes().get(start..end)?))
        })
    else {
        return problem_response(StatusCode::BAD_REQUEST);
    };
    if bytes.len() > SOURCE_BYTES_ADVERTISED {
        return state.response(json!({"outcome": "unavailable", "reason": "result_bound"}));
    }
    let content = match std::str::from_utf8(bytes) {
        Ok(text) => json!({"uri": uri, "mimeType": "text/plain", "text": text}),
        Err(_) => json!({
            "uri": uri,
            "mimeType": "application/octet-stream",
            "blob": data_encoding::BASE64.encode(bytes),
        }),
    };
    state.response(json!({"contents": [content]}))
}

fn sources_response(state: &FixtureState, fixture: SymbolFixture, body: &Value) -> Response {
    use rift_protocol::identity::{SourceAddress, SourceTarget};
    let Some(uri) = body["uri"]
        .as_str()
        .and_then(|value| SourceAddress::parse(value).ok())
    else {
        return problem_response(StatusCode::BAD_REQUEST);
    };
    let unavailable = || state.response(json!({"outcome":"unavailable","reason":"exact_release"}));
    let SourceTarget::Path(_) = uri.target() else {
        return unavailable();
    };
    let ids = fixture_declarations(fixture)
        .iter()
        .map(|name| collected_identity(fixture, name))
        .chain(NAMED_POSITIONS.iter().map(named_identity))
        .collect::<Vec<_>>();
    let mut syntax = Vec::new();
    let mut full_source = None;
    let mut next_index = 0_u64;
    for id in ids {
        let Some(page) = syntax_fixture(fixture, &json!({"fqdn":id})) else {
            continue;
        };
        let Ok(revision) =
            serde_json::from_value::<rift_protocol::revision::Revision>(page["revision"].clone())
        else {
            continue;
        };
        let origin = page
            .get("origin")
            .and_then(|value| serde_json::from_value(value.clone()).ok());
        for declaration in page["declarations"].as_array().into_iter().flatten() {
            let Ok(span) = serde_json::from_value::<rift_protocol::read::SourceUnitSpan>(
                declaration["span"].clone(),
            ) else {
                continue;
            };
            let Ok(selected) = rift_protocol::source_bytes::selected_source_address(
                &span,
                &revision,
                origin.as_ref(),
            ) else {
                continue;
            };
            if selected.without_range() != uri.without_range() {
                continue;
            }
            full_source = Some(source_fixture_text(&id, fixture));
            let elements = declaration["syntax"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let base = next_index;
            next_index += elements.len() as u64;
            for mut element in elements {
                let start = element["range"]["start"].as_u64().unwrap_or(0);
                let end = element["range"]["end"].as_u64().unwrap_or(0);
                if uri
                    .range()
                    .is_some_and(|range| start < range.start || end > range.end)
                {
                    continue;
                }
                let Some(object) = element.as_object_mut() else {
                    continue;
                };
                object.remove("source");
                object.insert("contribution".to_owned(), json!(selected));
                object.insert("unit".to_owned(), json!(uri.without_range()));
                let index = object["index"].as_u64().unwrap_or(0) + base;
                object.insert("index".to_owned(), json!(index));
                if let Some(parent) = object.get("parent").and_then(Value::as_u64) {
                    object.insert("parent".to_owned(), json!(parent + base));
                }
                syntax.push(element);
            }
        }
    }
    let Some(source) = full_source else {
        return unavailable();
    };
    let Some((start, end)) = source_fixture_range(&uri, source.len()) else {
        return unavailable();
    };
    let Some(text) = source.get(start..end) else {
        return unavailable();
    };
    let mut answer = json!({"contents":[{"uri":uri,"mimeType":"text/plain","text":text}]});
    if body["include"]
        .as_array()
        .is_some_and(|include| include.contains(&json!("syntax")))
    {
        answer["syntax"] = json!(syntax);
    }
    state.response(answer)
}

/// The syntax elements of the collected declaration `request` names, as a symbol read of
/// [`COLLECTED_SOURCE`] lists them: the item syntax element, then its visibility, name, parameters,
/// and body, in the fixture's view when the request names one. `None` for any other symbol.
fn syntax_fixture(fixture: SymbolFixture, request: &Value) -> Option<Value> {
    let id = request["fqdn"].as_str()?;
    if id == named_identity(&NAMED_POSITIONS[0]) {
        return Some(runtime_syntax_fixture(request));
    }
    if id == named_identity(&NAMED_POSITIONS[1]) {
        let source = GREETING_SOURCE.split("\n\n").next()?;
        return Some(syntax_fixture_page(
            id,
            &release_revision(id),
            &[json!({
                "index": 0,
                "unit": named_unit(&NAMED_POSITIONS[1]), "language": "python",
                "kind": "function_definition", "kinds": ["declaration", "definition"],
                "range": {"start": 0, "end": source.len()}, "source": source,
            })],
        ));
    }
    if id == named_identity(&NAMED_POSITIONS[2]) {
        let source = GREETING_MODEL_SOURCE.trim_end();
        return Some(syntax_fixture_page(
            id,
            &release_revision(id),
            &[json!({
                "index": 0,
                "unit": named_unit(&NAMED_POSITIONS[2]), "language": "python",
                "kind": "class_definition", "kinds": ["declaration", "definition"],
                "range": {"start": 0, "end": source.len()}, "source": source,
            })],
        ));
    }
    let name = fixture_declarations(fixture)
        .iter()
        .copied()
        .find(|name| collected_identity(fixture, name) == id)?;
    let source = fixture.source();
    let item = format!("pub fn {name}() {{}}");
    let start = source.find(&item)?;
    let parts = [
        ("function_item", 0, item.as_str()),
        ("visibility_modifier", 0, "pub"),
        ("identifier", "pub fn ".len(), name),
        ("parameters", "pub fn ".len() + name.len(), "()"),
        ("block", item.len() - "{}".len(), "{}"),
    ];
    let syntax_elements = parts
        .into_iter()
        .enumerate()
        .map(|(index, (kind, offset, source))| {
            let syntax_element_start = start + offset;
            let mut syntax_element = json!({
                "index": index, "unit": fixture.unit(), "language": "rust",
                "kind": kind,
                "range": {"start": syntax_element_start, "end": syntax_element_start + source.len()},
                "source": source,
            });
            if index == 0 {
                syntax_element["kinds"] = json!(["declaration", "definition"]);
            } else {
                syntax_element["parent"] = json!(0);
            }
            syntax_element
        })
        .collect::<Vec<_>>();
    Some(syntax_fixture_page(
        id,
        &release_revision(id),
        &syntax_elements,
    ))
}

fn syntax_fixture_page(id: &str, revision: &Value, syntax: &[Value]) -> Value {
    let root = &syntax[0];
    let span = json!({"unit":root["unit"],"range":root["range"]});
    let syntax = syntax
        .iter()
        .cloned()
        .map(|mut element| {
            element["contribution"] = span.clone();
            element
        })
        .collect::<Vec<_>>();
    let mut answer = json!({"fqdn":id,"revision":revision,"declarations":[{
        "span":span,"kind":root["kind"],
        "source":{"span":span,"text":root["source"]},
        "syntax":syntax
    }]});
    if let Some(origin) = release_origin(revision) {
        answer["origin"] = origin;
    }
    answer
}

fn release_origin(revision: &Value) -> Option<Value> {
    use rift_protocol::identity::{Registry, SymbolNamespace};
    let revision = rift_protocol::revision::Revision::parse(revision.as_str()?).ok()?;
    let SymbolNamespace::Package { manager, .. } = revision.owner()? else {
        return None;
    };
    let endpoint = Registry::default_for(&manager)?;
    Some(json!({"kind":"registry","endpoint":endpoint}))
}

/// The byte range of the runtime `len` declaration in the embedded standard library stub.
fn runtime_declaration() -> (usize, usize) {
    let builtins = python_runtime::builtins();
    let start = builtins
        .find("def len(")
        .expect("embedded stub declares len");
    let end = builtins[start..]
        .find('\n')
        .map_or(builtins.len(), |offset| start + offset);
    (start, end)
}

/// The item syntax element of the runtime `len` declaration, carrying the embedded standard library
/// stub's own bytes at its range, at the release the request names.
fn runtime_syntax_fixture(request: &Value) -> Value {
    let builtins = python_runtime::builtins();
    let (start, end) = runtime_declaration();
    let source = &builtins[start..end];
    let mut answer = syntax_fixture_page(
        &named_identity(&NAMED_POSITIONS[0]),
        &release_revision(&named_identity(&NAMED_POSITIONS[0])),
        &[json!({
            "index": 0,
            "unit": named_unit(&NAMED_POSITIONS[0]), "language": "python",
            "kind": "function_definition", "kinds": ["declaration", "definition"],
            "range": {"start": start, "end": end}, "source": source,
        })],
    );
    if let Some(revision) = request.get("revision") {
        answer["revision"] = revision.clone();
    }
    answer
}

/// The search page for `request`: in the precise phase, each collected declaration one of
/// its identifiers matches, at the best class any of them reaches. The broad phase
/// answers no further declaration unless the query is
/// [`BROAD_BODY_MATCH_QUERY`]. That query answers every declaration as a body match in
/// source order. [`BODY_MATCH_QUERY`] answers `beacon` as a body match. A publication
/// change adds `publication_changed`.
fn search_page(fixture: SymbolFixture, request: &Value, publication_changed: bool) -> Value {
    let (_, name, version) = fixture.package();
    if request
        .pointer("/context/packages")
        .and_then(Value::as_array)
        .is_some_and(|packages| {
            packages.iter().any(|package| {
                package["name"] == name
                    && package
                        .get("version")
                        .and_then(Value::as_str)
                        .is_some_and(|asked| asked != version)
            })
        })
    {
        return page(&[], &json!([]));
    }
    if request["query"] == BROAD_BODY_MATCH_QUERY {
        let items = if request["phase"] == "broad" {
            DECLARATIONS
                .into_iter()
                .map(|declaration| body_match_hit(fixture, declaration, request))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        return page(&items, &json!([]));
    }
    if request["phase"] != "precise" {
        return page(&[], &json!([]));
    }
    if request["query"] == BODY_MATCH_QUERY {
        return page(&[body_match_hit(fixture, "beacon", request)], &json!([]));
    }
    let identifiers: Vec<String> = request["identifiers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let with_source = includes_source(request);
    let items: Vec<Value> = matched_declarations(fixture, &identifiers)
        .map(|(declaration, class)| {
            let (_, field) = class_wire(class);
            canonical_search_hit(fixture, declaration, with_source, field)
        })
        .collect();
    let mut warnings = Vec::new();
    if !publication_changed {
        return page(&items, &json!(warnings));
    }
    let truncated = json!({
        "code": "publication_changed",
        "detail": "the publication changed during the read"
    });
    warnings.push(truncated);
    page(&items, &json!(warnings))
}

/// One body match retaining the declaration's original identity and source.
fn body_match_hit(fixture: SymbolFixture, declaration: &str, request: &Value) -> Value {
    canonical_search_hit(fixture, declaration, includes_source(request), "content")
}

/// Projects the original package facts through the shared canonical search result.
fn canonical_search_hit(
    fixture: SymbolFixture,
    declaration: &str,
    with_source: bool,
    field: &str,
) -> Value {
    let original = collected_hit(fixture, declaration, with_source);
    let matched_by = if field == "qualified_name" {
        "name"
    } else {
        field
    };
    let mut hit = json!({
        "hit": {"target": "symbol", "symbol": original["symbol"]},
        "unit": original["unit"],
        "range": original["range"],
        "line": original["line"],
        "matched_by": [matched_by]
    });
    if let Some(source) = original.get("source") {
        hit["source"] = source.clone();
    }
    hit
}

/// The pattern page for `request`: each match of its pattern in the collected source, in
/// offset order, with the declaration holding it and, when the request includes `source`,
/// the matched line and the declaration's source. `None` for a pattern that does not parse.
fn pattern_page(request: &Value) -> Option<Value> {
    let pattern = request["pattern"].as_str().unwrap_or_default();
    let pattern = rift_ranking::Pattern::parse(pattern, PATTERN_COMPILED_BYTES_MAX).ok()?;
    let with_source = includes_source(request);
    let items: Vec<Value> = pattern
        .matches(COLLECTED_SOURCE, 0..COLLECTED_SOURCE.len())
        .map(|matched| pattern_hit(&matched, with_source))
        .collect();
    let mut answer = page(&items, &json!([]));
    answer.as_object_mut()?.remove("documentation_revision");
    answer["pattern"] = request["pattern"].clone();
    Some(answer)
}

/// One match of [`COLLECTED_SOURCE`] as a pattern page item.
fn pattern_hit(matched: &std::ops::Range<usize>, with_source: bool) -> Value {
    let line_start = COLLECTED_SOURCE[..matched.start]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let line_end = COLLECTED_SOURCE[matched.start..]
        .find('\n')
        .map_or(COLLECTED_SOURCE.len(), |newline| matched.start + newline);
    let mut hit = json!({
        "package": package_value(COLLECTED),
        "unit": COLLECTED_UNIT,
        "range": {"start": matched.start, "end": matched.end},
        "line": COLLECTED_SOURCE[..matched.start].matches('\n').count() + 1,
        "size": COLLECTED_SOURCE.len()
    });
    if with_source {
        hit["source"] = json!(&COLLECTED_SOURCE[line_start..line_end]);
    }
    let holding = DECLARATIONS.into_iter().find(|declaration| {
        let range = declaration_range(COLLECTED_SOURCE, declaration);
        range.start <= matched.start && matched.end <= range.end
    });
    if let Some(declaration) = holding {
        let located = collected_hit(SymbolFixture::Valid, declaration, with_source);
        let mut held = json!({
            "hit": {"target":"symbol", "symbol": located["symbol"]},
            "unit": COLLECTED_UNIT, "matched_by":["content"],
            "range": located["range"],
            "line": located["line"]
        });
        if with_source {
            held["source"] = located["source"].clone();
        }
        hit["declaration"] = held;
    }
    hit
}

/// The bytes of [`COLLECTED_SOURCE`] one collected declaration spans.
fn declaration_range(source: &str, declaration: &str) -> std::ops::Range<usize> {
    let start = source
        .find(&format!("pub fn {declaration}("))
        .expect("every declaration sits in the collected source");
    start..start + format!("pub fn {declaration}() {{}}").len()
}

/// Original declarations carried by the selected collection.
fn fixture_declarations(fixture: SymbolFixture) -> &'static [&'static str] {
    match fixture {
        SymbolFixture::Itoa => &["Buffer"],
        SymbolFixture::CasePairs => &CASE_DECLARATIONS,
        SymbolFixture::Valid | SymbolFixture::InvalidIdentity => &DECLARATIONS,
    }
}

/// Collected declarations ordered by their best original or normalized identifier match.
fn matched_declarations(
    fixture: SymbolFixture,
    candidates: &[String],
) -> impl Iterator<Item = (&'static str, IdentifierMatchClass)> {
    let declarations = fixture_declarations(fixture);
    let mut matched: Vec<_> = declarations
        .iter()
        .filter_map(|declaration| {
            candidates
                .iter()
                .enumerate()
                .filter_map(|(position, candidate)| {
                    rift_ranking::identifier_match(candidate, declaration, declaration)
                        .map(|rank| (rank, position))
                })
                .min()
                .map(|rank| (*declaration, rank))
        })
        .collect();
    matched.sort_by_key(|(declaration, rank)| (*rank, *declaration));
    matched
        .into_iter()
        .map(|(declaration, (rank, _))| (declaration, rank.class()))
}

fn includes_source(request: &Value) -> bool {
    request["include"]["source"] == Value::Bool(true)
}

/// The wire spelling of `class`, and the field it was proved against.
const fn class_wire(class: IdentifierMatchClass) -> (&'static str, &'static str) {
    match class {
        IdentifierMatchClass::QualifiedExact => ("qualified_exact", "qualified_name"),
        IdentifierMatchClass::NameExact => ("name_exact", "name"),
        IdentifierMatchClass::NamePrefix => ("name_prefix", "name"),
        IdentifierMatchClass::Substring => ("substring", "qualified_name"),
    }
}

pub(crate) fn collected_identity(fixture: SymbolFixture, declaration: &str) -> String {
    let (_, name, _) = fixture.package();
    let language = if matches!(fixture, SymbolFixture::InvalidIdentity) {
        "python"
    } else {
        "rust"
    };
    rift_protocol::identity::SymbolAddress::new(
        &rift_protocol::read::Language::from_identity_segment(language)
            .expect("fixture language is supported"),
        &rift_protocol::identity::SymbolPath::declaration(
            vec![name.into()],
            vec![declaration.into()],
        ),
    )
    .expect("fixture package and literal public declaration are canonical")
    .as_str()
    .to_owned()
}

/// One original declaration with its canonical package identity and physical source unit.
pub(crate) fn collected_hit(fixture: SymbolFixture, declaration: &str, with_source: bool) -> Value {
    let source = fixture.source();
    let range = declaration_range(source, declaration);
    let line = source[..range.start].matches('\n').count() + 1;
    let package = package_value(fixture.package());
    let mut hit = json!({
        "package": package,
        "symbol": {
            "fqdn": collected_identity(fixture, declaration),
            "registry": package["registry"],
            "kind": "function",
            "language": "rust",
            "name": declaration,
            "origin": {
                "location": "dependency",
                "package": package,
                "source_kind": "authored"
            }
        },
        "unit": fixture.unit(),
        "range": {"start": range.start, "end": range.end},
        "line": line
    });
    if with_source {
        hit["source"] = json!(&source[range]);
    }
    hit
}

fn numbered_result(mut value: Value, key: &str, page: u64, max_results: u64) -> Value {
    let Some(items) = value[key].as_array() else {
        return value;
    };
    let pagination = rift_protocol::read::Pagination::new(page, max_results, items.len() as u64);
    let selected: Vec<_> = items
        .iter()
        .skip(pagination.offset())
        .take(usize::try_from(max_results).expect("fixture count fits usize"))
        .cloned()
        .collect();
    value[key] = json!(selected);
    value["pagination"] = serde_json::to_value(pagination).expect("pagination");
    if key == "items" {
        value["revision"] = value["corpus_revision"].clone();
    }
    value
}

/// One empty global collection for every default read in this test process.
pub(crate) fn empty_endpoint() -> &'static str {
    static ENDPOINT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ENDPOINT.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("global fixture runtime")
                .block_on(async move {
                    let server = GlobalFixture::start_with(FixtureOptions {
                        empty: true,
                        ..FixtureOptions::default()
                    })
                    .await
                    .expect("empty global fixture");
                    send.send(server.endpoint.clone())
                        .expect("fixture endpoint receiver");
                    std::future::pending::<()>().await;
                    drop(server);
                });
        });
        receive
            .recv_timeout(Duration::from_secs(10))
            .expect("empty global fixture endpoint")
    })
}

/// Sets the ordinary workspace endpoint unless the fixture already selects one.
pub(crate) fn configure_empty(root: &std::path::Path) -> std::io::Result<()> {
    let path = root.join("rift.toml");
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let Ok(mut document) = contents.parse::<toml_edit::DocumentMut>() else {
        return Ok(());
    };
    if document.get("global").is_some_and(|table| {
        table.get("endpoint").is_some()
            || table.get("enabled").and_then(toml_edit::Item::as_bool) == Some(false)
    }) {
        return Ok(());
    }
    document["global"]["endpoint"] = toml_edit::value(empty_endpoint());
    std::fs::write(path, document.to_string())
}

fn empty_response(
    state: &FixtureState,
    path: &str,
    body: &Value,
    number: u64,
    limit: u64,
) -> Response {
    if path.ends_with("/stats") {
        return json_response(
            &serde_json::from_str::<Value>(include_str!("fixtures/global/empty-stats.json"))
                .expect("empty stats"),
        );
    }
    let number = body["page"].as_u64().unwrap_or(number);
    let limit = body["max_results"].as_u64().unwrap_or(limit);
    let pagination = json!({"page":number,"pages":0,"max_results":limit,"total":0});
    if path.ends_with("/symbols") || path.ends_with("/edges") {
        let symbols: Vec<_> = requested_ids(&body["fqdn"])
            .into_iter()
            .map(|fqdn| json!({"fqdn":fqdn,"candidates":[],"pagination":pagination}))
            .collect();
        let revision = body
            .get("revision")
            .filter(|revision| !revision.is_null())
            .cloned()
            .unwrap_or_else(|| json!("pkg:cargo/demo@1.0.0"));
        return state.response(json!({"revision":revision,"symbols":symbols}));
    }
    if path.ends_with("/search") {
        let mut page: Value = serde_json::from_str(include_str!("fixtures/global/empty-page.json"))
            .expect("empty page");
        page["pagination"] = pagination;
        if let Some(pattern) = body.get("pattern") {
            page["pattern"] = pattern.clone();
        }
        return state.response(page);
    }
    if path.ends_with("/sources") {
        if body.get("positions").is_none() {
            return state.response(json!({"outcome":"unavailable","reason":"no_results_found"}));
        }
        let results: Vec<_> = body["positions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|position| json!({"position":position,"outcome":"missing"}))
            .collect();
        return state.response(json!({"results":results}));
    }
    StatusCode::NOT_FOUND.into_response()
}

/// The index has package edges in both directions even after a project kept its own incoming
/// claim.
fn installed_python_edges(request: &Value) -> Value {
    let source = named_source(&NAMED_POSITIONS[1])
        .with_range(rift_protocol::read::TextRange {
            start: 0,
            end: GREETING_SOURCE
                .split("\n\n")
                .next()
                .expect("greet declaration")
                .len() as u64,
        })
        .expect("greet source");
    let target = named_address(&NAMED_POSITIONS[2]);
    let symbols = requested_ids(&request["fqdn"])
        .into_iter()
        .map(|seed| {
            let candidates = if seed == named_address(&NAMED_POSITIONS[1]) {
                let mut edge = json!({"kind":"references","kinds":["references"],
                    "entries":[{"range":{"start":0,"end":1},"derivation":"resolution"}]});
                if request["direction"] == json!("in") {
                    edge["from"] = json!(named_source(&NAMED_POSITIONS[2]));
                    edge["from_symbol"] = json!(target);
                    edge["to"] = seed.clone();
                } else {
                    edge["from"] = json!(source);
                    edge["to"] = json!(target);
                }
                vec![json!({"sources":[source],"edges":[edge]})]
            } else {
                Vec::new()
            };
            let page = request["page"].as_u64().unwrap_or(1);
            let max = request["max_results"].as_u64().unwrap_or(10);
            let pagination =
                rift_protocol::read::Pagination::new(page, max, candidates.len() as u64);
            json!({"fqdn":seed,"candidates":candidates,"pagination":pagination})
        })
        .collect::<Vec<_>>();
    json!({"revision":named_release(&NAMED_POSITIONS[1]),"symbols":symbols,
        "analyzer_revision":"analyzer-v1","corpus_revision":"corpus-v1"})
}
