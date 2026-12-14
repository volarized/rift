//! Served read requests and responses validate against their advertised schemas.

#[cfg(unix)]
use crate::fake_engine;
use crate::global_api;
use crate::python_runtime_environment;
use crate::workspace_client;
// The text checks of `symbols`, `search`, and `symbols` results, and their own tests; this
// suite alone declares it.
#[path = "text_complete/mod.rs"]
mod text_complete;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

use global_api::GlobalFixture;
use jsonschema::Validator;
use rift_index::WorkspaceIndexLimits;
use rift_mcp::RiftMcp;
use rift_protocol::error::{ErrorCode, RetryDirective};
use rmcp::ServiceExt as _;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Most pages one corpus request may walk before the gate fails.
const FOLLOWED_PAGES_MAX: usize = 16;

#[path = "surface_corpus.rs"]
mod surface_corpus;
use surface_corpus::corpus;

/// Keeps release metadata coverage on the supported HTTP client contract.
async fn release_symbol(fixture: &surface_corpus::SurfaceFixture) -> TestResult<Value> {
    let client = rift_cloud_client::GlobalClient::new(rift_cloud_client::Config {
        endpoint: fixture.global.endpoint.clone(),
        token_env: "RIFT_TEST_UNUSED_SURFACE_TOKEN".into(),
        ..Default::default()
    })?;
    let request = serde_json::from_value(json!({
        "fqdn": crate::global_api::collected_identity(crate::global_api::SymbolFixture::Valid, "helper_beacon"),
        "registry":"crates.io", "include":{"history":true,"documentation":true}
    }))?;
    Ok(serde_json::to_value(
        client.symbol_with_evidence(&request).await?.value,
    )?)
}

fn arguments(value: &Value) -> TestResult<serde_json::Map<String, Value>> {
    value
        .as_object()
        .cloned()
        .ok_or_else(|| "tool arguments must be an object".into())
}

/// The result rows a paginated answer pages: search hits or symbol hits. None for a tool
/// whose result carries no pagination.
fn paged_rows<'result>(name: &str, structured: &'result Value) -> Option<&'result [Value]> {
    if name != "search" {
        return None;
    }
    match structured["answer"]["result"].as_str() {
        Some("bindings") => structured["answer"]["bindings"]
            .as_array()
            .map(Vec::as_slice),
        Some("graph") => structured["answer"]["triples"]
            .as_array()
            .map(Vec::as_slice),
        _ => None,
    }
}

fn assert_validates(validator: &Validator, instance: &Value, context: &str) {
    let failures: Vec<String> = validator
        .iter_errors(instance)
        .map(|failure| failure.to_string())
        .collect();
    assert!(
        failures.is_empty(),
        "{context} must validate against the advertised schema: {failures:#?}\ninstance: {instance:#}"
    );
}

/// Verifies source-unit resolvers and client-visible result fields.
fn assert_wire_hygiene(name: &str, request: &Value, structured: &Value) {
    let context = format!("{name} result");
    let structured = if matches!(name, "symbols" | "edges") {
        &structured["symbols"][0]
    } else {
        structured
    };
    let reaches_dependencies = request_reaches_dependencies(name, request)
        .expect("a validated exact request carries a canonical symbol FQDN");
    assert_source_unit_ids_use_served_resolvers(structured, &context, reaches_dependencies);
    assert!(
        structured.get("warnings").is_none(),
        "{context}: {structured:#}"
    );
    assert!(
        structured["documentation"].get("warnings").is_none(),
        "{context}: {structured:#}"
    );
    if name == "symbols" {
        let include = request["include"].as_array();
        for candidate in structured["candidates"].as_array().into_iter().flatten() {
            for source in candidate["sources"].as_array().into_iter().flatten() {
                assert!(source["language"].is_string(), "{source:#}");
                assert!(source["origin"].is_object(), "{source:#}");
                for field in ["signatures", "documentation"] {
                    if !include
                        .is_some_and(|fields| fields.iter().any(|selected| selected == field))
                    {
                        assert!(
                            source.get(field).is_none(),
                            "unrequested {field}: {source:#}"
                        );
                    }
                }
            }
        }
        for retired in ["history", "edges", "declarations", "syntax_element"] {
            assert!(
                structured.get(retired).is_none(),
                "{retired}: {structured:#}"
            );
        }
    }
    if name == "search"
        && let Some(rows) = structured["answer"]["bindings"].as_array()
    {
        for row in rows {
            if row.get("hit").is_some() {
                assert!(
                    !(row.get("path").is_some() && row.get("unit").is_some()),
                    "one retrieved location per binding: {row}"
                );
                if row.get("path").is_some() {
                    assert!(
                        workspace_client::query::literal(row, "path").is_ok(),
                        "literal source path: {row}"
                    );
                }
                if row.get("unit").is_some() {
                    assert!(
                        workspace_client::query::iri(row, "unit").is_ok(),
                        "source unit IRI: {row}"
                    );
                }
                for field in ["source", "score"] {
                    if row.get(field).is_some() {
                        assert!(
                            workspace_client::query::literal(row, field).is_ok(),
                            "typed retrieved field: {row}"
                        );
                    }
                }
            }
        }
    }
}

/// Exact retrieval reaches the released owner its canonical identity names.
fn request_reaches_dependencies(name: &str, request: &Value) -> Option<bool> {
    use rift_protocol::{identity::SymbolNamespace, symbol_read::SymbolFqdns};
    if name == "symbols" {
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(request.clone()).ok()?;
        return Some(params.source.as_ref().is_some_and(|source| {
            source.namespace() != rift_protocol::identity::SourceNamespace::Local
        }));
    }
    if name == "edges" {
        let names = serde_json::from_value::<SymbolFqdns>(request["fqdn"].clone()).ok()?;
        return Some(names.iter().any(|name| {
            matches!(
                name.namespace(),
                SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. }
            )
        }));
    }
    if name != "search" {
        return Some(false);
    }
    let statement = request["query"].as_str()?;
    Some(
        statement.contains("scope")
            && (statement.contains("\"global\"") || statement.contains("\"all\"")),
    )
}

#[test]
fn exact_reads_require_the_fqdn_field() {
    use rift_protocol::{
        mcp_edges::EdgesParams, mcp_symbol::SymbolsParams, read::SymbolSyntaxParams,
    };

    let address = "rift://symbol/local/~/rust/app#beacon";
    for field in ["fqdn", "id", "symbol"] {
        let request = json!({ (field): address });
        let accepted = field == "fqdn";
        assert_eq!(
            serde_json::from_value::<SymbolsParams>(
                json!({(field):"rift://symbol/rust/app#beacon"})
            )
            .is_ok(),
            accepted
        );
        assert_eq!(
            serde_json::from_value::<EdgesParams>(request.clone()).is_ok(),
            accepted
        );
        assert_eq!(
            serde_json::from_value::<SymbolSyntaxParams>(request).is_ok(),
            accepted
        );
    }
}

#[test]
fn exact_request_owner_controls_source_resolvers_and_refuses_malformed_identity() -> TestResult {
    use rift_protocol::identity::{SymbolFqdn, SymbolNamespace};
    let package = global_api::collected_identity(global_api::SymbolFixture::Valid, "beacon");
    let runtime = global_api::named_identity(&global_api::NAMED_POSITIONS[0]);
    let local = SymbolFqdn::new(
        SymbolNamespace::Local,
        &rift_protocol::read::Language::from_identity_segment("rust")?,
        &rift_protocol::identity::SymbolPath::from_module(vec!["beacon".into()]),
    )?
    .as_str()
    .to_owned();
    for (identity, reaches_dependencies) in [(package, true), (runtime, true), (local, false)] {
        assert_eq!(
            request_reaches_dependencies("edges", &json!({"fqdn": identity})),
            Some(reaches_dependencies)
        );
    }
    let package_source = json!({"unit": global_api::COLLECTED_UNIT});
    assert_source_unit_ids_use_served_resolvers(&package_source, "released source", true);
    assert!(
        std::panic::catch_unwind(|| {
            assert_source_unit_ids_use_served_resolvers(&package_source, "project source", false);
        })
        .is_err()
    );
    for request in [json!({"fqdn": "beacon"}), json!({})] {
        assert_eq!(request_reaches_dependencies("symbols", &request), None);
        assert!(
            std::panic::catch_unwind(|| assert_wire_hygiene("symbols", &request, &json!({})))
                .is_err()
        );
    }
    assert_eq!(
        request_reaches_dependencies(
            "search",
            &json!({"query": "SELECT ?hit { SERVICE :search { ?hit :query \"beacon\"; :scope \"global\"; :index ?index } }"})
        ),
        Some(true)
    );
    assert_eq!(
        request_reaches_dependencies("symbols", &json!({"fqdn":"rift://symbol/rust/demo#beacon"})),
        Some(false)
    );
    Ok(())
}

/// Walks `value`, proving every `rift://source/` identity uses a resolver the request can
/// reach: the project resolver always, and the Cargo resolver when the exact owner or
/// search scope reaches the packages the global API serves.
fn assert_source_unit_ids_use_served_resolvers(
    value: &Value,
    context: &str,
    reaches_dependencies: bool,
) {
    match value {
        Value::String(text) => {
            if text.starts_with("rift://source?") {
                let uri = rift_protocol::identity::SourceAddress::parse(text)
                    .expect("a canonical source address");
                if uri.namespace() == rift_protocol::identity::SourceNamespace::Local {
                    assert_eq!(uri.selector("project"), Some("local"), "{context}: {text}");
                    assert_eq!(uri.selector("worktree"), Some("local"), "{context}: {text}");
                }
            }
            if let Some(rest) = text.strip_prefix("rift://source/") {
                let qualified_project = rest
                    .strip_prefix("rift.sources.project/")
                    .and_then(|path| path.split_once('/'))
                    .is_some_and(|(selection, source)| {
                        rift_protocol::identity::SourceDigest::parse(selection).is_ok()
                            && rift_protocol::identity::SourceDigest::parse(source).is_ok()
                    });
                let served = rest.starts_with("project/")
                    || qualified_project
                    || (reaches_dependencies && rest.starts_with("cargo/"));
                assert!(
                    served,
                    "{context} source-unit id must use a served resolver: {text}"
                );
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_source_unit_ids_use_served_resolvers(item, context, reaches_dependencies);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                assert_source_unit_ids_use_served_resolvers(item, context, reaches_dependencies);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Builds the shared fixture workspace and serves it to one client.
async fn served_fixture() -> TestResult<(
    surface_corpus::SurfaceFixture,
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
)> {
    served_fixture_with_source(None).await
}

async fn served_fixture_with_source(
    source: Option<&str>,
) -> TestResult<(
    surface_corpus::SurfaceFixture,
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
)> {
    served_fixture_with_configuration(source, None).await
}

async fn served_fixture_with_configuration(
    source: Option<&str>,
    search: Option<&rift_protocol::configuration::SearchConfiguration>,
) -> TestResult<(
    surface_corpus::SurfaceFixture,
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
)> {
    served_fixture_with_setup(source, search, false, false).await
}

async fn served_fixture_with_setup(
    source: Option<&str>,
    search: Option<&rift_protocol::configuration::SearchConfiguration>,
    canonical_change: bool,
    complete_selection: bool,
) -> TestResult<(
    surface_corpus::SurfaceFixture,
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
)> {
    let fixture = if complete_selection {
        let fixture = surface_corpus::SurfaceFixture::start_with_configuration(Ok).await?;
        // Positive remote queries select only the collected release. The default fixture
        // keeps its unavailable path dependency and unserved standard-library requirements.
        let manifest_path = fixture.root().join("Cargo.toml");
        let manifest = std::fs::read_to_string(&manifest_path)?;
        let dependency = "\n[dependencies]\nhelper = { path = \"../helper\" }\n";
        assert!(manifest.contains(dependency));
        std::fs::write(manifest_path, manifest.replacen(dependency, "\n", 1))?;
        std::fs::write(
            fixture.root().join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )?;
        let configuration_path = fixture.root().join("rift.toml");
        let configuration = std::fs::read_to_string(&configuration_path)?;
        let language = "[languages.python.lsp]";
        assert!(configuration.contains(language));
        let selected = "[languages.rust]\nstdlib = false\n[languages.python]\nstdlib = false\n[languages.python.lsp]";
        std::fs::write(
            configuration_path,
            configuration.replacen(language, selected, 1),
        )?;
        let path = fixture.root().join("lib.rs");
        let original = std::fs::read_to_string(&path)?;
        assert!(fixture.root().join("change_witness.rs").is_file());
        std::fs::write(path, format!("{original}pub mod change_witness;\n"))?;
        rift_history::fixture::commit_all(fixture.root(), "declare the original change module");
        fixture
    } else {
        surface_corpus::SurfaceFixture::start_with_configuration(Ok).await?
    };
    if let Some(search) = search {
        let path = fixture.root().join("rift.toml");
        let written = std::fs::read_to_string(&path)?;
        let table = format!(
            "[search]\nsymbol_alternatives_work = {}\nsymbol_alternatives_lowercase_work = {}\n\n[dependencies]",
            search.symbol_alternatives_work, search.symbol_alternatives_lowercase_work
        );
        assert!(written.contains("[dependencies]"));
        assert!(!written.contains("[search]\n"));
        std::fs::write(path, written.replacen("[dependencies]", &table, 1))?;
    }
    if let Some(source) = source {
        std::fs::write(fixture.root().join("alternatives.rs"), source)?;
        if complete_selection {
            let path = fixture.root().join("lib.rs");
            let original = std::fs::read_to_string(&path)?;
            std::fs::write(path, format!("{original}pub mod alternatives;\n"))?;
        }
    }
    if canonical_change {
        let path = fixture.root().join("lib.rs");
        let original = std::fs::read_to_string(&path)?;
        std::fs::write(
            path,
            format!("{original}#[path=\"change_witness.rs\"] pub mod changed;\n"),
        )?;
        rift_history::fixture::commit_all(fixture.root(), "admit canonical change witness");
    }
    let server = RiftMcp::build(fixture.root(), WorkspaceIndexLimits::default()).await?;
    let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let service = server
            .serve(server_transport)
            .await
            .expect("server must initialize");
        service.waiting().await.expect("server must stop cleanly");
    });
    let client = ().serve(client_transport).await?;
    workspace_client::await_workspace_ready(&client).await?;
    Ok((fixture, client, server_task))
}

async fn served_canonical_miss_fixture(
    source: Option<&str>,
    search: Option<&rift_protocol::configuration::SearchConfiguration>,
) -> TestResult<(
    surface_corpus::SurfaceFixture,
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
)> {
    served_fixture_with_setup(source, search, false, true).await
}

/// Builds an absent exact request from an observed owner, language and logical path.
async fn absent_request(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &str,
    language: &str,
    revision: Option<&str>,
) -> TestResult<Value> {
    use rift_protocol::identity::SymbolFqdn;
    let anchor = workspace_client::captured_seed(client, "beacon_one", "lib.rs").await?;
    let anchor = SymbolFqdn::parse(&anchor)?;
    let mut declarations = anchor.path().declarations().to_vec();
    name.clone_into(declarations.last_mut().ok_or("observed declaration name")?);
    let missing = SymbolFqdn::new(
        anchor.namespace().with_registry(None)?,
        &rift_protocol::read::Language::from_identity_segment(language)?,
        &anchor.path().with_declarations(declarations),
    )?;
    let mut request = workspace_client::symbol_request(missing.as_str())?;
    if let Some(revision) = revision {
        request["revision"] = json!(format!("rift://revision/git/{revision}"));
    }
    Ok(request)
}

/// Search examples follow the default scope. Symbol candidate examples keep public addresses
/// and explicit source selectors, independent of the search default.
#[tokio::test]
async fn tools_list_examples_follow_the_default_scope() -> TestResult {
    for global in [false, true] {
        let fixture = surface_corpus::SurfaceFixture::start_with_configuration(Ok).await?;
        if global {
            let path = fixture.root().join("rift.toml");
            let written = std::fs::read_to_string(&path)?;
            assert!(!written.contains("[search]\n"));
            std::fs::write(
                path,
                format!("{written}\n[search]\ndefault_scope = \"global\"\n"),
            )?;
        }
        let server = RiftMcp::build(fixture.root(), WorkspaceIndexLimits::default()).await?;
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server must initialize");
            service.waiting().await.expect("server must stop cleanly");
        });
        let client = ().serve(client_transport).await?;
        workspace_client::await_workspace_ready(&client).await?;
        let tools = client.list_all_tools().await?;
        for name in ["search", "symbols"] {
            let tool = tools
                .iter()
                .find(|tool| tool.name == name)
                .ok_or_else(|| format!("{name} absent"))?;
            let schema = Value::Object(tool.input_schema.as_ref().clone());
            let validator = jsonschema::validator_for(&schema)?;
            let examples = schema["examples"]
                .as_array()
                .ok_or_else(|| format!("{name} lists no examples"))?;
            assert!(!examples.is_empty(), "{name}");
            for example in examples {
                assert_validates(&validator, example, &format!("{name} example"));
                let text = example.to_string();
                assert_eq!(
                    text.contains("serde_core"),
                    global && name == "search",
                    "{name} example under global = {global}: {text}"
                );
            }
        }
        client.cancel().await?;
        server_task.await?;
    }
    Ok(())
}

/// A complete selection reports its requested address and established absence.
#[tokio::test]
async fn symbols_proved_miss_reports_matches_and_schema_validates() -> TestResult {
    let (_fixture, client, server_task) = served_canonical_miss_fixture(None, None).await?;
    let validators = tool_validators(&client.list_all_tools().await?)?;
    let (input, output) = validators.get("symbols").ok_or("symbols advertised")?;
    let request = absent_request(&client, "beacon_ane", "rust", None).await?;
    assert_validates(input, &request, "symbols request");
    assert!(
        input.is_valid(&json!({"fqdn": request["fqdn"], "include":["signatures","documentation"]}))
    );
    for invalid in [
        json!({"fqdn":request["fqdn"], "include":["history","edges"]}),
        json!({"fqdn":request["fqdn"], "include":{"history":true}}),
        json!({"fqdn":request["fqdn"], "include":["source","source"]}),
        json!({"fqdn":request["fqdn"], "exclude":["other"]}),
    ] {
        assert!(!input.is_valid(&invalid), "{invalid}");
    }
    let result = client
        .call_tool(tools_call_request("symbols", &request)?)
        .await?;
    assert_definite_miss(output, &result)?;
    assert!(!output.is_valid(&json!({"outcome":"missing"})));
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

fn assert_definite_miss(output: &Validator, result: &CallToolResult) -> TestResult {
    assert_eq!(result.is_error, Some(false), "{result:?}");
    let [content] = result.content.as_slice() else {
        return Err("a definite miss carries one text block".into());
    };
    let text = &content.as_text().ok_or("a text block")?.text;
    let answer = result
        .structured_content
        .as_ref()
        .ok_or("structured answer absent")?;
    assert_validates(output, answer, "symbols miss");
    let miss = &answer["symbols"][0];
    let id = miss["fqdn"].as_str().ok_or("the missing address")?;
    assert_eq!(text.lines().next(), Some(id));
    assert_eq!(miss["candidates"], json!([]));
    assert_eq!(miss["pagination"]["total"], 0);
    assert!(miss.get("outcome").is_none());
    Ok(())
}

#[tokio::test]
async fn symbols_exact_reads_honor_alternatives_work_limits() -> TestResult {
    let search = rift_protocol::configuration::SearchConfiguration {
        symbol_alternatives_work: 1,
        symbol_alternatives_lowercase_work: 24,
        ..Default::default()
    };
    let (_fixture, client, server_task) =
        served_canonical_miss_fixture(None, Some(&search)).await?;
    let validators = tool_validators(&client.list_all_tools().await?)?;
    let (_, output) = validators.get("symbols").ok_or("symbols advertised")?;
    for request in [
        absent_request(&client, "İ", "rust", None).await?,
        absent_request(&client, "İ", "python", None).await?,
        absent_request(&client, "İ", "rust", Some("baseline")).await?,
    ] {
        let result = client
            .call_tool(tools_call_request("symbols", &request)?)
            .await?;
        assert_definite_miss(output, &result)?;
    }
    let id = workspace_client::captured_seed(&client, "beacon_one", "lib.rs").await?;
    for (include, has_signatures) in [(json!(["signatures"]), true), (json!([]), false)] {
        let mut request = workspace_client::symbol_request(&id)?;
        request["include"] = include;
        let result = client
            .call_tool(tools_call_request("symbols", &request)?)
            .await?;
        assert_eq!(result.is_error, Some(false), "{result:?}");
        text_complete::assert_text_states("symbols", &result);
        let answer = result.structured_content.ok_or("exact answer absent")?;
        assert_validates(output, &answer, "symbols found");
        let entry = &answer["symbols"][0];
        assert_eq!(entry["fqdn"], request["fqdn"]);
        assert_eq!(
            entry["candidates"][0]["sources"][0]
                .get("signatures")
                .is_some(),
            has_signatures
        );
        assert!(entry.get("outcome").is_none());
    }
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn symbols_miss_bounds_matches_with_many_similar_declarations() -> TestResult {
    use std::fmt::Write as _;

    let source = (0..160).fold(String::new(), |mut source, index| {
        writeln!(source, "pub fn beacon_load_configuration_{index:07}() {{}}")
            .expect("a string write succeeds");
        source
    });
    let (_fixture, client, server_task) =
        served_canonical_miss_fixture(Some(&source), None).await?;
    let validators = tool_validators(&client.list_all_tools().await?)?;
    let (_, output) = validators.get("symbols").ok_or("symbols advertised")?;
    let name = "x".repeat(rift_protocol::read::SYMBOL_NAME_CHARACTERS_MAX);
    let request = absent_request(&client, &name, "rust", None).await?;
    let result = client
        .call_tool(tools_call_request("symbols", &request)?)
        .await?;
    assert_definite_miss(output, &result)?;
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn symbols_captures_requested_revision_and_keeps_remote_matches() -> TestResult {
    let (fixture, client, server_task) = served_canonical_miss_fixture(None, None).await?;
    let validators = tool_validators(&client.list_all_tools().await?)?;
    let (_, output) = validators.get("symbols").ok_or("symbols advertised")?;
    for revision in [None, Some("baseline")] {
        let request = absent_request(&client, "change_witnesz", "rust", revision).await?;
        let result = client
            .call_tool(tools_call_request("symbols", &request)?)
            .await?;
        assert_definite_miss(output, &result)?;
    }

    let remote = release_symbol(&fixture).await?;
    assert!(
        remote["symbol"]["fqdn"]
            .as_str()
            .is_some_and(|id| id.contains("/cargo/"))
    );
    assert!(
        !remote["declarations"]
            .as_array()
            .ok_or("released declarations")?
            .is_empty()
    );
    for request in [
        json!({"query":"helper_beacon","scope":"global","include":{}}),
        json!({"query":"helper_beacon","scope":"all","include":{}}),
        json!({"query":"helper_beacon","scope":"all","include":{},"max_results":1,"page":100}),
    ] {
        let request = serde_json::to_value(workspace_client::query::retrieval(
            &serde_json::from_value(request)?,
        )?)?;
        let answer =
            call_tool_retrying_acceptance(&client, tools_call_request("search", &request)?)
                .await?
                .structured_content
                .ok_or("remote discovery")?;
        assert!(answer.get("warnings").is_none(), "{answer:#}");
    }
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Public result branches and retained serving facts observed through the live SDK.
#[derive(Default)]
struct CorpusArms {
    multi_page_results: usize,
    past_end_pages: usize,
    dependency_units: usize,
    search_dependency_units: usize,
    literal_at_identities: usize,
    escaped_identities: usize,
    release_history_edges: usize,
    query_forms: BTreeSet<String>,
    query_terms: BTreeSet<String>,
}

impl CorpusArms {
    fn observe(&mut self, structured: &Value) {
        self.dependency_units += dependency_unit_count(&structured["declarations"]);
        self.search_dependency_units += dependency_unit_count(&structured["answer"]["bindings"]);
        self.release_history_edges +=
            structured["history"]["edges"]
                .as_array()
                .map_or(0, |edges| {
                    edges
                        .iter()
                        .filter(|edge| {
                            edge["edge"]
                                .as_str()
                                .is_some_and(|name| name.ends_with("_in_release"))
                        })
                        .count()
                });
        for identity in source_units(structured) {
            if identity.contains('@') && !identity.contains("%40") {
                self.literal_at_identities += 1;
            }
            if identity.contains('%') {
                self.escaped_identities += 1;
            }
        }
        if let Some(form) = structured["answer"]["result"].as_str() {
            self.query_forms.insert(form.to_owned());
        }
        let mut pending = vec![&structured["answer"]];
        while let Some(value) = pending.pop() {
            match value {
                Value::Object(object) => {
                    if let Some(kind) = object.get("type").and_then(Value::as_str) {
                        self.query_terms.insert(kind.to_owned());
                    }
                    pending.extend(object.values());
                }
                Value::Array(values) => pending.extend(values),
                _ => {}
            }
        }
    }

    fn assert_proven(&self) {
        assert!(
            self.multi_page_results > 0 && self.past_end_pages > 0,
            "retained multi-page and past-end results: {}/{}",
            self.multi_page_results,
            self.past_end_pages
        );
        assert!(
            self.dependency_units > 0,
            "exact package declarations retain source units"
        );
        assert!(
            self.search_dependency_units > 0,
            "query bindings retain package source units"
        );
        assert!(
            self.release_history_edges > 0,
            "a package symbol's history carries release edges"
        );
        assert!(
            self.literal_at_identities > 0 && self.escaped_identities > 0,
            "literal @ and percent-encoded source identities remain valid: {}/{}",
            self.literal_at_identities,
            self.escaped_identities,
        );
        for form in ["bindings", "boolean", "graph"] {
            assert!(
                self.query_forms.contains(form),
                "missing live result form {form}: {:?}",
                self.query_forms
            );
        }
        for kind in ["iri", "blank_node", "literal", "language_literal"] {
            assert!(
                self.query_terms.contains(kind),
                "missing live RDF term {kind}: {:?}",
                self.query_terms
            );
        }
    }
}

/// Every source identity one answer's syntax elements carry under `unit`.
fn source_units(structured: &Value) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![structured];
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(members) => {
                for (key, member) in members {
                    let identity = match member {
                        Value::String(identity) => Some(identity.as_str()),
                        Value::Object(term)
                            if term.get("type").and_then(Value::as_str) == Some("iri") =>
                        {
                            term.get("value").and_then(Value::as_str)
                        }
                        _ => None,
                    };
                    if matches!(key.as_str(), "unit" | "uri")
                        && let Some(identity) = identity
                        && (identity.starts_with("rift://source/project/")
                            || identity.starts_with("rift://source?namespace=local&"))
                    {
                        found.push(identity.to_owned());
                    } else {
                        pending.push(member);
                    }
                }
            }
            Value::Array(entries) => pending.extend(entries),
            _ => {}
        }
    }
    found
}

/// How many of `rows`, the hits of one paginated answer, carry `unit` in place of `path`.
fn dependency_unit_count(rows: &Value) -> usize {
    rows.as_array()
        .into_iter()
        .flatten()
        .filter(|hit| hit.get("unit").is_some())
        .count()
}

/// Compiles one input and one output validator per advertised tool.
fn tool_validators(
    tools: &[rmcp::model::Tool],
) -> TestResult<BTreeMap<String, (Validator, Validator)>> {
    let mut validators = BTreeMap::new();
    for tool in tools {
        let input = Value::Object(tool.input_schema.as_ref().clone());
        let output = tool
            .output_schema
            .as_ref()
            .map(|schema| Value::Object(schema.as_ref().clone()))
            .ok_or_else(|| format!("tool {} must advertise an output schema", tool.name))?;
        validators.insert(
            tool.name.to_string(),
            (
                jsonschema::validator_for(&input)?,
                jsonschema::validator_for(&output)?,
            ),
        );
    }
    Ok(validators)
}

/// Most attempts one corpus request retries before giving up on acceptance.
const ACCEPTANCE_ATTEMPTS_MAX: usize = 8;

/// Calls one tool, retrying the failure the server advertises as
/// `retry: same_request`: the failure reports movement between one
/// request's snapshot and its acceptance, and the wire contract answers
/// that race with a bounded retry rather than a failure.
async fn call_tool_retrying_acceptance(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    params: CallToolRequestParams,
) -> TestResult<rmcp::model::CallToolResult> {
    let mut last_failure = String::new();
    for _attempt in 0..ACCEPTANCE_ATTEMPTS_MAX {
        let result = client.call_tool(params.clone()).await?;
        if result.is_error != Some(true) {
            return Ok(result);
        }
        let failure = workspace_client::tool_failure(&result)?;
        if failure.retry != RetryDirective::SameRequest {
            return Err(format!("the tool failed: {}", failure.text).into());
        }
        last_failure = failure.text;
    }
    Err(format!(
        "the server kept refusing a retryable corpus request: {last_failure}; request {} {:?}",
        params.name, params.arguments,
    )
    .into())
}

#[tokio::test]
async fn every_tool_result_validates_against_served_output_schema() -> TestResult {
    let (fixture, client, server_task) = served_fixture().await?;
    let warmup =
        workspace_client::query::retrieval(&serde_json::from_value(json!({"query":"beacon"}))?)?;
    workspace_client::query_after_population(&client, &warmup).await?;
    let tools = client.list_all_tools().await?;
    let advertised: BTreeSet<&str> = tools
        .iter()
        .filter(|tool| tool.name != "feedback")
        .map(|tool| tool.name.as_ref())
        .collect();
    let covered: BTreeSet<&str> = corpus().iter().map(|(name, _)| *name).collect();
    assert_eq!(
        advertised, covered,
        "every advertised read tool has a corpus request"
    );
    let validators = tool_validators(&tools)?;
    let mut arms = CorpusArms::default();
    for (name, request) in surface_corpus::prepared_corpus(&client).await? {
        let (input, output) = validators.get(name).ok_or("advertised corpus tool")?;
        let mut request = request;
        let mut followed = 0usize;
        let mut expected_page = request["page"].as_u64().unwrap_or(1);
        let mut past_end = false;

        loop {
            assert!(
                followed <= FOLLOWED_PAGES_MAX,
                "bounded retained page walk: {name}"
            );
            assert_validates(input, &request, &format!("{name} request"));
            let result =
                call_tool_retrying_acceptance(&client, tools_call_request(name, &request)?).await?;
            text_complete::assert_text_states(name, &result);
            let structured = result
                .structured_content
                .ok_or("structured corpus result")?;
            assert_validates(output, &structured, &format!("{name} result"));
            assert_wire_hygiene(name, &request, &structured);
            let structured = if matches!(name, "symbols" | "edges") {
                structured["symbols"][0].clone()
            } else {
                structured
            };
            arms.observe(&structured);
            let Some(page) = structured.get("pagination") else {
                break;
            };
            let page_number = page["page"].as_u64().ok_or("page number")?;
            let pages = page["pages"].as_u64().ok_or("page count")?;
            assert_eq!(page_number, expected_page, "requested page number");
            if pages > 1 {
                arms.multi_page_results += 1;
            }
            if page_number > pages {
                if let Some(rows) = paged_rows(name, &structured) {
                    assert!(rows.is_empty(), "past-end page is empty: {structured}");
                }
                arms.past_end_pages += 1;
                break;
            }
            if page_number < pages || (!past_end && pages > 1) {
                followed += 1;
                expected_page = page_number + 1;
                past_end = page_number == pages;
                request["page"] = json!(expected_page);
                if let Some(revision) = structured.get("revision") {
                    request["revision"] = revision.clone();
                }
                continue;
            }
            break;
        }
    }
    assert_complete_remote_binding(&validators, &mut arms).await?;
    arms.observe(&release_symbol(&fixture).await?);
    arms.assert_proven();
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

async fn assert_complete_remote_binding(
    validators: &BTreeMap<String, (Validator, Validator)>,
    arms: &mut CorpusArms,
) -> TestResult {
    // The incomplete default context above proves refusals. This separately accepted
    // context proves a positive remote binding without claiming those missing facts.
    let (_complete, complete_client, complete_task) =
        served_fixture_with_setup(None, None, false, true).await?;
    let request = workspace_client::query::retrieval(&serde_json::from_value(json!({
        "query":"helper_beacon", "scope":"global", "include":{"source": true}
    }))?)?;
    let request = serde_json::to_value(request)?;
    let (input, output) = validators.get("search").ok_or("search validators")?;
    assert_validates(input, &request, "complete remote query request");
    let result =
        call_tool_retrying_acceptance(&complete_client, tools_call_request("search", &request)?)
            .await?;
    text_complete::assert_text_states("search", &result);
    let structured = result
        .structured_content
        .ok_or("complete remote bindings")?;
    assert_validates(output, &structured, "complete remote query result");
    let rows = workspace_client::query::rows(&structured)?;
    assert!(
        !rows.is_empty(),
        "complete collected release supplies bindings: {structured}"
    );
    for row in rows {
        let unit = workspace_client::query::iri(row, "unit")?;
        let (owner, _) = rift_protocol::identity::parse_source_unit_identity(unit)?;
        assert!(
            matches!(owner, Some(rift_protocol::identity::SymbolNamespace::Package { name, .. })
            if name == "demo"),
            "original collected source owner: {unit}"
        );
    }
    arms.observe(&structured);
    complete_client.cancel().await?;
    complete_task.await?;
    Ok(())
}

/// Every advertised tool carries at least one authored request example and
/// one authored result example, and each example validates against the
/// schema that carries it. The examples ride the exported document into the
/// docs, so a drifted example is a contract defect the same way a drifted
/// schema is - and a future tool cannot ship exampleless.
#[test]
fn every_tool_example_validates_against_its_advertised_schemas() -> TestResult {
    let document: Value = serde_json::from_str(&rift_mcp::schema::schema_document())?;
    let tools = document["tools"]
        .as_array()
        .ok_or("the exported document must list tools")?;
    assert!(!tools.is_empty(), "the exported document must list tools");
    for tool in tools {
        let name = tool["name"]
            .as_str()
            .ok_or("every exported tool must carry a name")?;
        for plane in ["input_schema", "output_schema"] {
            let schema = &tool[plane];
            let examples = schema["examples"]
                .as_array()
                .unwrap_or_else(|| panic!("tool {name} must carry at least one {plane} example"));
            assert!(
                !examples.is_empty(),
                "tool {name} must carry at least one {plane} example"
            );
            let validator = jsonschema::validator_for(schema)?;
            for (index, example) in examples.iter().enumerate() {
                assert_validates(
                    &validator,
                    example,
                    &format!("{name} {plane} example {index}"),
                );
            }
        }
    }
    Ok(())
}

/// The served input schema's verdict on a request the server refuses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputSchema {
    /// The schema admits the request, and the server alone refuses it.
    Admits,
    /// The schema states the rule too, and the server enforces it for a caller that
    /// validates nothing.
    Refuses,
}

/// Removed selection arguments refuse in the schema; malformed SPARQL reaches the parser.
fn traversal_refusal_corpus(target: &str, seed: &str) -> Vec<(Value, InputSchema, ErrorCode)> {
    vec![
        (
            json!({"query":"ASK {}", "rev":"main", "traversal":{"seed":target}}),
            InputSchema::Refuses,
            ErrorCode::InvalidRequest,
        ),
        (
            json!({"query":"ASK {}", "traversal":{"seed":seed,"direction":"out"}}),
            InputSchema::Refuses,
            ErrorCode::InvalidRequest,
        ),
        (
            json!({"query":"ASK {}", "scope":"global"}),
            InputSchema::Refuses,
            ErrorCode::InvalidRequest,
        ),
        (
            json!({"query":"ASK {}", "change":{"base":"baseline","head":"HEAD"}}),
            InputSchema::Refuses,
            ErrorCode::InvalidRequest,
        ),
        (
            json!({"query":"SELECT {"}),
            InputSchema::Admits,
            ErrorCode::InvalidRequest,
        ),
        (
            json!({"query":"ASK {}", "language":"cypher"}),
            InputSchema::Refuses,
            ErrorCode::InvalidRequest,
        ),
    ]
}

/// Every refused walk draws its code, and the served input schema admits exactly the ones
/// the server alone refuses. A refusal carries no structured content, so the corpus walk
/// above cannot hold these requests.
#[tokio::test]
async fn every_refused_traversal_carries_its_code_and_the_schema_verdict() -> TestResult {
    let (_directory, client, server_task) = served_fixture().await?;
    let validators = tool_validators(&client.list_all_tools().await?)?;
    let (input_validator, _output_validator) = validators
        .get("search")
        .ok_or("search must be advertised")?;
    let target = workspace_client::captured_seed(&client, "callee", "traversal_callee.py").await?;
    let seed =
        workspace_client::captured_seed(&client, "calls_callee", "traversal_caller.py").await?;
    for (request, verdict, code) in traversal_refusal_corpus(&target, &seed) {
        assert_eq!(
            input_validator.is_valid(&request),
            verdict == InputSchema::Admits,
            "the served input schema's verdict on {request:#}"
        );
        let failure = workspace_client::failed_call(
            client
                .call_tool(tools_call_request("search", &request)?)
                .await,
        )?;
        assert_eq!(failure.code, code, "{request:#} {failure:?}");
    }

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A language engine serving call hierarchy answers the two outgoing arms the embedded
/// engine above never does. A seed the ready engine prepares no item at refuses
/// `capability_unavailable`, naming the seed's kind, and an engine that announced no work
/// answers with `engine_readiness_unconfirmed`. Each request validates against the served
/// input schema, and the answer against the served output schema.
#[cfg(unix)]
#[tokio::test]
async fn outgoing_walks_over_scripted_engines_match_the_served_schemas() -> TestResult {
    let (_engine, configuration) = fake_engine::rust_engine(fake_engine::READY_UNPREPARED_ENGINE)?;
    let (_directory, client, _server_task) = workspace_client::served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname=\"surface_fixture\"\nversion=\"1.0.0\"\n[lib]\npath=\"lib.rs\"\n",
            ),
            ("lib.rs", "pub struct Beacon;\n"),
        ],
        Some(configuration),
    )
    .await?;
    let validators = tool_validators(&client.list_all_tools().await?)?;
    let (input_validator, output_validator) = validators
        .get("search")
        .ok_or("search must be advertised")?;
    workspace_client::call_retrying_acceptance(
        &client,
        workspace_client::tool_request(
            "search",
            &json!({ "query": "ASK { ?symbol a :Symbol; :name 'Beacon' }" }),
        ),
    )
    .await?;
    let beacon = workspace_client::captured_seed(&client, "Beacon", "lib.rs").await?;
    let unprepared = serde_json::to_value(workspace_client::query::path(&beacon, ":calls")?)?;
    assert_validates(
        input_validator,
        &unprepared,
        "an outgoing walk from a struct",
    );
    let unavailable = workspace_client::call_retrying_acceptance(
        &client,
        tools_call_request("search", &unprepared)?,
    )
    .await?;
    assert_validates(
        output_validator,
        &unavailable,
        "static capture establishes an empty call answer",
    );
    assert!(
        workspace_client::query::rows(&unavailable)?.is_empty(),
        "{unavailable}"
    );
    client.cancel().await?;

    let (_engine, (_directory, client, _server_task)) = fake_engine::scripted_calls_workspace(
        fake_engine::UNANNOUNCED_WORK,
        fake_engine::SERVED_LINES,
    )
    .await?;
    let caller = workspace_client::captured_seed(&client, "caller", "lib.rs").await?;
    let unconfirmed = serde_json::to_value(workspace_client::query::path(&caller, ":calls")?)?;
    assert_validates(input_validator, &unconfirmed, "an outgoing walk");
    let mut diagnostics = workspace_client::ReadDiagnostics::capture()?;
    let structured = workspace_client::call_retrying_acceptance(
        &client,
        workspace_client::tool_request("search", &unconfirmed),
    )
    .await?;
    assert_validates(
        output_validator,
        &structured,
        "an unconfirmed engine's walk",
    );
    assert!(
        !workspace_client::query::rows(&structured)?.is_empty(),
        "{structured}"
    );
    assert!(structured.get("warnings").is_none(), "{structured}");
    assert!(
        diagnostics
            .take()?
            .iter()
            .any(|warning| warning["code"] == "engine_readiness_unconfirmed")
    );
    client.cancel().await?;
    Ok(())
}

/// A named runtime call validates against the schema and establishes edge coverage.
#[cfg(unix)]
#[tokio::test]
async fn a_runtime_walk_with_captured_sources_matches_the_served_schema() -> TestResult {
    let global = GlobalFixture::start_with(global_api::FixtureOptions {
        python_collection: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         request_timeout = \"10s\"\nconnect_timeout = \"5s\"\n\n\
         [languages.python.lsp]\nembedded = \"ty\"\n",
        global.endpoint
    );
    let (_directory, client, _server_task) = workspace_client::served_prepared_workspace(
        &[("pyproject.toml", "[build-system]\nrequires=[\"setuptools==80.9.0\"]\nbuild-backend=\"setuptools.build_meta\"\n[tool.setuptools]\npy-modules=[\"caller\"]\n"), (
            "caller.py",
            "import json\n\n\ndef caller() -> int:\n    return len([1])\n",
        )],
        Some(configuration),
        python_runtime_environment::prepare,
    )
    .await?;
    let validators = tool_validators(&client.list_all_tools().await?)?;
    let (input_validator, output_validator) = validators
        .get("search")
        .ok_or("search must be advertised")?;
    let caller = workspace_client::captured_seed(&client, "caller", "caller.py").await?;
    let walk = json!({"query":format!("SELECT ?symbol {{ <{caller}> :calls ?symbol }}")});
    assert_validates(input_validator, &walk, "an outgoing walk");
    let mut diagnostics = workspace_client::ReadDiagnostics::capture()?;
    let structured = workspace_client::call_retrying_acceptance(
        &client,
        workspace_client::tool_request("search", &walk),
    )
    .await?;
    assert_validates(
        output_validator,
        &structured,
        "an outgoing walk naming package callees",
    );
    let rows = workspace_client::query::rows(&structured)?;
    assert_eq!(rows.len(), 1, "{structured}");
    assert_eq!(
        workspace_client::query::iri(&rows[0], "symbol")?,
        "rift://symbol/stdlib/cpython/~/python/builtins#len",
        "{structured}"
    );
    assert!(structured.get("warnings").is_none(), "{structured}");
    assert!(
        diagnostics
            .take()?
            .iter()
            .all(|warning| warning["code"] != "edge_coverage_missing")
    );
    client.cancel().await?;
    Ok(())
}

/// Unknown symbol request members are refused by the schema. Search requests with
/// `packages` beside the `local` scope or a revision are schema-valid and runtime-refused:
/// project reads consult no package, and package facts follow the current tree alone.
/// A refusal carries no structured content, so the corpus above cannot hold them.
#[tokio::test]
async fn unknown_members_and_invalid_package_selections_are_refused() -> TestResult {
    let (_directory, client, server_task) = served_fixture().await?;
    let validators = tool_validators(&client.list_all_tools().await?)?;
    let warmup = workspace_client::query::retrieval(&serde_json::from_value(
        json!({"query": "helper_beacon"}),
    )?)?;
    workspace_client::query_after_population(&client, &warmup).await?;
    let packages = json!([{ "manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0" }]);
    let id = workspace_client::captured_seed(&client, "beacon_one", "lib.rs").await?;
    let requests = [
        (
            "symbols",
            json!({ "fqdn": workspace_client::symbol_request(&id)?["fqdn"], "unknown": true }),
        ),
        (
            "search",
            json!({ "query": "helper_beacon", "scope": "local", "packages": packages }),
        ),
        (
            "search",
            json!({ "query": "helper_beacon", "scope": "global", "revision": "rift://revision/git/main", "packages": packages }),
        ),
    ];
    for (name, producer) in requests {
        let request = if name == "search" {
            serde_json::to_value(workspace_client::query::retrieval(
                &serde_json::from_value(producer.clone())?,
            )?)?
        } else {
            producer.clone()
        };
        let (input_validator, _) = validators
            .get(name)
            .ok_or_else(|| format!("{name} is advertised"))?;
        if name == "symbols" {
            assert!(
                !input_validator.is_valid(&request),
                "unknown request members refuse in schema"
            );
        } else {
            assert_validates(input_validator, &request, &format!("{name} request"));
        }
        let failure = workspace_client::failed_call(
            client.call_tool(tools_call_request(name, &request)?).await,
        )?;
        assert_eq!(
            failure.code,
            ErrorCode::InvalidRequest,
            "{request}: {}",
            failure.text
        );
        if name == "symbols" {
            assert!(
                failure.message.contains("tool symbols")
                    && failure.message.contains("accepted binding, fqdn, include")
                    && !failure.message.contains("accepted packages"),
                "the schema refusal lists exact retrieval fields: {request}: {}",
                failure.message
            );
        } else {
            let field = if producer.get("revision").is_some() {
                "field scope"
            } else {
                "field packages"
            };
            assert!(
                failure.message.contains(field),
                "the refusal names the field: {request}: {}",
                failure.message
            );
        }
    }

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A `pattern` the server refuses is a schema-valid request answered with the refusal the
/// read path names: beside another result-set selector or a tree the trigram index does
/// not hold, out of syntax, and past the compiled-size bound it is `invalid_request`;
/// beside `target: "documentation"` it is `capability_unavailable`.
#[tokio::test]
async fn search_pattern_refusals_carry_their_codes() -> TestResult {
    let (_directory, client, server_task) = served_fixture().await?;
    let refused = [
        (
            json!({ "pattern": "beacon", "query": "beacon" }),
            ErrorCode::InvalidRequest,
        ),
        (
            json!({ "pattern": "beacon", "revision": "rift://revision/git/main" }),
            ErrorCode::InvalidRequest,
        ),
        (json!({ "pattern": "beacon(" }), ErrorCode::InvalidRequest),
        (json!({ "pattern": r"\w{2000}" }), ErrorCode::InvalidRequest),
        (
            json!({ "pattern": "beacon", "target": "documentation" }),
            ErrorCode::CapabilityUnavailable,
        ),
    ];
    for (producer, code) in refused {
        let arguments = serde_json::to_value(workspace_client::query::retrieval(
            &serde_json::from_value(producer)?,
        )?)?;
        let failure = workspace_client::failed_call(
            client
                .call_tool(tools_call_request("search", &arguments)?)
                .await,
        )?;
        assert_eq!(failure.code, code, "{arguments}: {failure:?}");
    }

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// How long a test waits for the history store to hold the fixture's two commits.
const COMMIT_FILL_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// The poll interval a test asks again at while the history store lags.
const COMMIT_FILL_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// A commit hit, once the background fill holds the fixture's second commit, validates
/// against the served output schema and carries the commit's message, author, and paths.
#[tokio::test]
async fn a_commit_search_hit_validates_against_the_served_output_schema() -> TestResult {
    let (_fixture, client, server_task) = served_fixture().await?;
    let validators = tool_validators(&client.list_all_tools().await?)?;
    let (input_validator, output_validator) =
        validators.get("search").ok_or("search is advertised")?;
    let request = json!({"query": "SELECT ?message ?message_truncated ?author_name ?email ?path ?paths_truncated { SERVICE :search { ?hit :query 'witness'; :target 'commit'; :hit ?entry . ?entry :commit ?commit . ?commit :message ?message; :message_truncated ?message_truncated; :author ?author; :paths ?paths; :paths_truncated ?paths_truncated . ?author :name ?author_name; :email ?email . ?paths :index 0; :value ?path } }"});
    assert_validates(input_validator, &request, "commit search request");

    let deadline = tokio::time::Instant::now() + COMMIT_FILL_WAIT_MAX;
    let structured = loop {
        let result =
            call_tool_retrying_acceptance(&client, tools_call_request("search", &request)?).await?;
        text_complete::assert_text_states("search", &result);
        let structured = result
            .structured_content
            .ok_or("search must return structured content")?;
        if structured["answer"]["bindings"]
            .as_array()
            .is_some_and(|hits| !hits.is_empty())
        {
            break structured;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(
                format!("the history store never answered the commit: {structured}").into(),
            );
        }
        tokio::time::sleep(COMMIT_FILL_POLL).await;
    };

    assert_validates(output_validator, &structured, "commit search result");
    assert_wire_hygiene("search", &request, &structured);
    let rows = workspace_client::query::rows(&structured)?;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    for (field, expected) in [
        ("message", "introduce the change witness\n"),
        ("message_truncated", "false"),
        ("author_name", "Rift Fixture"),
        ("email", "fixture@rift.invalid"),
        ("path", "change_witness.rs"),
        ("paths_truncated", "false"),
    ] {
        assert_eq!(workspace_client::query::literal(row, field)?, expected);
    }

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A revision spelling past the advertised form - a reflog selector, or an ancestry suffix
/// followed by a path - refuses `invalid_request` naming the field that carried it.
/// Every read reports the revision it answered at: a git reference answers at the commit
/// it resolves to, a reported tree revision pins a later read, and a tree the index no
/// longer serves refuses `resource_not_found` naming the tree it serves. A `cached=true`
/// source reads the index state and answers sources that read back the same bytes.
#[tokio::test]
async fn reads_report_their_revision_and_a_moved_tree_refuses() -> TestResult {
    let (_directory, client, server_task) = served_fixture().await?;
    let id = workspace_client::captured_seed(&client, "beacon_one", "lib.rs").await?;
    let request = workspace_client::symbol_request(&id)?;
    let address = request["fqdn"].clone();
    let current = structured_answer(&client, "symbols", &request).await?;
    let query = serde_json::to_value(workspace_client::query::declaration("beacon_one", "lib.rs"))?;
    let captured = structured_answer(&client, "search", &query).await?;
    let tree = captured["revision"]
        .as_str()
        .ok_or("tree revision")?
        .to_owned();
    assert!(tree.starts_with("rift://revision/tree/"), "{captured:#}");
    let pinned = json!({ "fqdn": address, "revision": tree });
    let selected = structured_answer(&client, "symbols", &pinned).await?;
    assert_eq!(
        selected, current,
        "the selected tree keeps its candidate sources"
    );
    let at_main = json!({ "fqdn": address, "revision": "rift://revision/git/main" });
    let committed = structured_answer(&client, "symbols", &at_main).await?;
    let source = &committed["symbols"][0]["candidates"][0]["sources"][0]["uri"];
    let uri =
        rift_protocol::identity::SourceAddress::parse(source.as_str().ok_or("commit source")?)?;
    let commit_id = uri.selector("revision").ok_or("source commit")?;
    assert!(
        commit_id.len() == 40 && commit_id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "a reference answers at the commit it resolves to: {committed:#}"
    );
    for (revision, expected) in [("main", true), ("HEAD", true), ("baseline", false)] {
        let source = format!(
            "rift://source?namespace=local&project=local&worktree=local&revision={revision}&path=lib.rs"
        );
        let request = json!({"fqdn":address,"revision":"rift://revision/git/main","source":source,"binding":{}});
        let answer = structured_answer(&client, "symbols", &request).await?;
        if expected {
            assert_eq!(answer, committed, "references to the same commit agree");
        } else {
            assert_eq!(answer["symbols"][0]["outcome"], "unavailable");
            assert_eq!(answer["symbols"][0]["reason"], "selection");
        }
    }
    let source_only =
        json!({"fqdn":address,"source":"rift://source?namespace=local&revision=main&path=lib.rs"});
    assert_eq!(
        structured_answer(&client, "symbols", &source_only).await?,
        committed
    );
    let cached =
        json!({"fqdn":address,"source":"rift://source?namespace=local&cached=true&path=lib.rs"});
    let staged = structured_answer(&client, "symbols", &cached).await?;
    let staged_source = rift_protocol::identity::SourceAddress::parse(
        staged["symbols"][0]["candidates"][0]["sources"][0]["uri"]
            .as_str()
            .ok_or("index source")?,
    )?;
    assert_eq!(staged_source.selector("cached"), Some("true"), "{staged:#}");
    assert_eq!(
        staged_source.range(),
        uri.range(),
        "the index holds the committed bytes"
    );
    let mut texts = Vec::new();
    for source in [&staged_source, &uri] {
        let resource = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new(
                source.to_string(),
            ))
            .await?;
        let [rmcp::model::ResourceContents::TextResourceContents { text, .. }] =
            resource.contents.as_slice()
        else {
            return Err(format!("text bytes at {source}").into());
        };
        texts.push(text.clone());
    }
    assert!(texts[0].contains("beacon_one"), "{}", texts[0]);
    assert_eq!(texts[0], texts[1]);
    let moved = json!({ "fqdn": address, "revision": "rift://revision/tree/0000000000000000.1".to_owned() });
    let refused = workspace_client::failed_call(
        client
            .call_tool(tools_call_request("symbols", &moved)?)
            .await,
    )?;
    assert_eq!(
        refused.code,
        ErrorCode::ResourceNotFound,
        "{}",
        refused.text
    );
    assert!(refused.message.contains(&tree), "{}", refused.message);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

async fn structured_answer(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tool: &'static str,
    arguments: &Value,
) -> TestResult<Value> {
    let result = client
        .call_tool(tools_call_request(tool, arguments)?)
        .await?;
    assert_ne!(
        result.is_error,
        Some(true),
        "{tool} {arguments}: {result:?}"
    );
    Ok(result.structured_content.ok_or("structured answer")?)
}

#[tokio::test]
async fn a_revision_spelling_past_the_advertised_form_refuses_naming_the_field() -> TestResult {
    let (_directory, client, server_task) = served_fixture().await?;
    let id = workspace_client::captured_seed(&client, "beacon_one", "lib.rs").await?;
    let refused = [
        (
            "symbols",
            json!({ "fqdn": workspace_client::symbol_request(&id)?["fqdn"], "revision": "rift://revision/git/HEAD@{1}" }),
            "field revision",
        ),
        (
            "search",
            json!({ "change": { "base": "HEAD~1/lib.rs" } }),
            "field change.base",
        ),
    ];
    for (name, producer, field) in refused {
        let arguments = if name == "search" {
            serde_json::to_value(workspace_client::query::retrieval(
                &serde_json::from_value(producer)?,
            )?)?
        } else {
            producer
        };
        let failure = workspace_client::failed_call(
            client
                .call_tool(tools_call_request(name, &arguments)?)
                .await,
        )?;
        assert_eq!(
            failure.code,
            ErrorCode::InvalidRequest,
            "{arguments}: {}",
            failure.text
        );
        assert!(
            failure.message.contains(field),
            "{arguments}: {}",
            failure.message
        );
    }

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A commit search takes `query` alone: beside another selector, a revision, a package
/// argument, a path selector, or a `scope` past `local`, the server refuses
/// `invalid_request` naming the field.
#[tokio::test]
async fn search_commit_refusals_name_the_field() -> TestResult {
    let (_directory, client, server_task) = served_fixture().await?;
    let packages = json!([{ "manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0" }]);
    let refused = [
        (json!({ "pattern": "witness" }), "pattern"),
        (json!({ "change": { "base": "baseline" } }), "change"),
        (
            json!({ "revision": "rift://revision/git/main" }),
            "revision",
        ),
        (json!({ "packages": packages, "scope": "all" }), "packages"),
        (json!({ "paths": { "include": ["lib.rs"] } }), "paths"),
        (json!({ "scope": "global" }), "scope"),
    ];
    for (extra, field) in refused {
        let mut arguments = json!({ "target": "commit", "query": "witness" });
        if let (Some(arguments), Some(extra)) = (arguments.as_object_mut(), extra.as_object()) {
            arguments.extend(extra.clone());
        }
        let arguments = serde_json::to_value(workspace_client::query::retrieval(
            &serde_json::from_value(arguments)?,
        )?)?;
        let failure = workspace_client::failed_call(
            client
                .call_tool(tools_call_request("search", &arguments)?)
                .await,
        )?;
        assert_eq!(
            failure.code,
            ErrorCode::InvalidRequest,
            "{arguments}: {}",
            failure.text
        );
        assert!(
            failure.message.contains(&format!("field {field}")),
            "the refusal names {field}: {arguments}: {}",
            failure.message
        );
    }

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

fn tools_call_request(name: &'static str, value: &Value) -> TestResult<CallToolRequestParams> {
    Ok(CallToolRequestParams::new(name).with_arguments(arguments(value)?))
}

/// MCP types a tool's `outputSchema` as an object schema, `type: "object"` at the top; a
/// client that validates the listing, such as the MCP Python SDK, refuses `tools/list`
/// without it, so a tagged-union result declares the type beside its `oneOf`.
#[tokio::test]
async fn every_advertised_output_schema_declares_the_object_type() -> TestResult {
    let (_directory, client, server_task) = served_fixture().await?;
    let tools = client.list_all_tools().await?;
    let mut missing = Vec::new();
    for tool in &tools {
        let Some(schema) = tool.output_schema.as_deref() else {
            continue;
        };
        if schema.get("type").and_then(Value::as_str) != Some("object") {
            missing.push(tool.name.to_string());
        }
    }
    assert!(
        missing.is_empty(),
        "tools/list advertises output schemas without `type: object`: {missing:?}"
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Whether one property schema accepts `null` beside another value.
fn has_null_arm(property: &Value) -> bool {
    let null_type = property["type"]
        .as_array()
        .is_some_and(|kinds| kinds.len() > 1 && kinds.contains(&json!("null")));
    let null_branch = property["anyOf"]
        .as_array()
        .is_some_and(|branches| branches.len() > 1 && branches.contains(&json!({"type": "null"})));
    null_type || null_branch
}

/// Every property below `syntax element` that its object does not require and whose schema
/// accepts `null` beside another value, named by the path to it.
fn optional_null_properties(syntax_element: &Value, path: &str, found: &mut Vec<String>) {
    match syntax_element {
        Value::Object(object) => {
            let required = object.get("required").and_then(Value::as_array);
            let properties = object.get("properties").and_then(Value::as_object);
            found.extend(
                properties
                    .into_iter()
                    .flatten()
                    .filter(|(name, property)| {
                        has_null_arm(property)
                            && !required.is_some_and(|names| names.contains(&json!(name)))
                    })
                    .map(|(name, _)| format!("{path}/{name}")),
            );
            for (key, child) in object {
                optional_null_properties(child, &format!("{path}/{key}"), found);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                optional_null_properties(item, &format!("{path}/{index}"), found);
            }
        }
        _ => {}
    }
}

/// A wire model omits an absent optional answer field, so no output property a served schema
/// does not require accepts `null`: the arm would advertise a value no answer carries. A
/// required property may keep it, the form reserved for a `null` the server treats apart from
/// absence.
#[tokio::test]
async fn no_advertised_optional_output_property_accepts_null() -> TestResult {
    let (_directory, client, server_task) = served_fixture().await?;
    let tools = client.list_all_tools().await?;
    let mut found = Vec::new();
    for tool in &tools {
        let output = tool
            .output_schema
            .as_ref()
            .map(|schema| Value::Object(schema.as_ref().clone()))
            .ok_or_else(|| format!("tool {} must advertise an output schema", tool.name))?;
        optional_null_properties(&output, &format!("{}/output_schema", tool.name), &mut found);
    }
    assert!(
        found.is_empty(),
        "tools/list advertises optional output properties that accept null: {found:#?}"
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Every optional input parameter shows what omitting it means: a `null` arm, which the
/// server reads as absence, or the `default` the server applies.
#[tokio::test]
async fn every_advertised_optional_input_accepts_null_or_names_its_default() -> TestResult {
    let (_directory, client, server_task) = served_fixture().await?;
    let tools = client.list_all_tools().await?;
    let mut missing = Vec::new();
    for tool in &tools {
        let input = tool.input_schema.as_ref();
        let required = input
            .get("required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (name, property) in input
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if !required.contains(&json!(name))
                && !has_null_arm(property)
                && property.get("default").is_none()
            {
                missing.push(format!("{}/input_schema/{name}", tool.name));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "optional inputs that neither accept null nor name a default: {missing:#?}"
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Every selected answer list uses the same page counts and typed input refusals.
#[tokio::test]
async fn paging_lists_validate_at_boundaries_and_refuse_invalid_counts() -> TestResult {
    let (_fixture, client, server_task) = served_fixture().await?;
    let tools = client.list_all_tools().await?;
    let validators = tool_validators(&tools)?;
    let id = workspace_client::captured_seed(&client, "beacon_one", "lib.rs").await?;
    let query = "SELECT ?value { VALUES ?value { 1 2 } } ORDER BY ?value";
    for (name, mut request, total, maximum) in [
        (
            "search",
            json!({"query": query}),
            2,
            rift_protocol::query::QUERY_MAX_RESULTS,
        ),
        (
            "symbols",
            workspace_client::symbol_request(&id)?,
            1,
            rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
        ),
        (
            "search",
            json!({"query": format!("SELECT ?element {{ ?element a :SyntaxElement; :of <{id}>; :index 0 }} ORDER BY ?element")}),
            1,
            rift_protocol::query::QUERY_MAX_RESULTS,
        ),
    ] {
        let (input, output) = validators.get(name).ok_or("paged tool validator")?;
        for page in 1..=total + 1 {
            request["page"] = json!(page);
            request["max_results"] = json!(1);
            assert_validates(input, &request, "paged request");
            let answer = structured_answer(&client, name, &request).await?;
            assert_validates(output, &answer, "paged answer");
            let revision = answer["revision"].clone();
            let answer = if matches!(name, "symbols") {
                answer["symbols"][0].clone()
            } else {
                answer
            };
            assert_eq!(
                answer["pagination"],
                json!({"page":page,"pages":total,"max_results":1,"total":total})
            );
            let rows = if name == "search" {
                &answer["answer"]["bindings"]
            } else {
                &answer["candidates"]
            };
            assert_eq!(
                rows.as_array().ok_or("answer rows")?.len(),
                usize::from(page <= total)
            );
            request["revision"] = revision;
        }
        for (field, value) in [
            ("page", 0),
            ("max_results", 0),
            ("max_results", maximum + 1),
        ] {
            request["page"] = json!(1);
            request["max_results"] = json!(1);
            request[field] = json!(value);
            assert!(!input.is_valid(&request));
            assert_page_refusal(&client, name, &request).await?;
        }
    }
    for query in [
        "SELECT ?value { VALUES ?value {} }",
        "CONSTRUCT { <urn:fixture:subject> <urn:fixture:predicate> ?value } WHERE { VALUES ?value {} }",
        "SELECT ?value { VALUES ?value { 1 2 3 } } ORDER BY ?value LIMIT 2 OFFSET 1",
        "DESCRIBE <urn:fixture:absent>",
        "ASK { VALUES ?value { 1 } }",
    ] {
        let request = json!({"query":query,"max_results":2});
        let answer = structured_answer(&client, "search", &request).await?;
        let (input, output) = validators.get("search").ok_or("query validator")?;
        assert_validates(input, &request, "query request");
        assert_validates(output, &answer, "query answer");
        if answer["answer"]["result"] == "boolean" {
            assert!(answer.get("pagination").is_none());
        } else {
            let total = u64::from(query.contains("LIMIT 2")) * 2;
            assert_eq!(
                answer["pagination"],
                json!({"page":1,"pages":u64::from(total > 0),"max_results":2,"total":total})
            );
        }
    }
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

async fn assert_page_refusal(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &'static str,
    request: &Value,
) -> TestResult {
    if name == "symbols" {
        let result = client.call_tool(tools_call_request(name, request)?).await?;
        assert_eq!(result.is_error, Some(false));
        let answer = result
            .structured_content
            .ok_or("typed result-bound refusal")?;
        assert_eq!(answer["symbols"][0]["outcome"], "unavailable");
        assert_eq!(answer["symbols"][0]["reason"], "result_bound");
        return Ok(());
    }
    let failure =
        workspace_client::failed_call(client.call_tool(tools_call_request(name, request)?).await)?;
    assert_eq!(
        failure.code,
        ErrorCode::InvalidRequest,
        "{name}: {failure:?}"
    );
    Ok(())
}

async fn assert_candidate_source(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    source: &Value,
) -> TestResult {
    assert_eq!(source["language"], "typescript");
    assert!(
        !source["signatures"]
            .as_array()
            .ok_or("overload signatures")?
            .is_empty()
    );
    assert!(
        !source["documentation"]
            .as_array()
            .ok_or("source documentation")?
            .is_empty()
    );
    let uri = rift_protocol::identity::SourceAddress::parse(
        source["uri"].as_str().ok_or("source address")?,
    )?;
    assert_eq!(uri.selector("project"), Some("local"));
    assert_eq!(uri.selector("worktree"), Some("local"));
    let resource = client
        .read_resource(rmcp::model::ReadResourceRequestParams::new(uri.to_string()))
        .await?;
    let [
        rmcp::model::ResourceContents::TextResourceContents {
            uri: returned,
            text,
            ..
        },
    ] = resource.contents.as_slice()
    else {
        return Err("selected source bytes".into());
    };
    assert_eq!(returned, &uri.to_string());
    let range = uri.range().ok_or("selected range")?;
    assert_eq!(text.len() as u64, range.end - range.start);
    Ok(())
}

#[tokio::test]
async fn symbols_candidates_select_sources_and_bindings_through_the_served_tool() -> TestResult {
    let (_directory, client, server_task) = workspace_client::served_workspace(&[
        ("package.json", "{}"),
        ("index.ts", "/** String form. */\nexport function open(value: string): string;\n/** Number form. */\nexport function open(value: number): number;\n/** Implementation. */\nexport function open(value: unknown) { return value; }\nexport interface Merge { value: string }\nexport function Merge() {}\nexport type Pair = number;\nexport const Pair = 0;\n"),
    ], None).await?;
    workspace_client::await_workspace_ready(&client).await?;
    let validators = tool_validators(&client.list_all_tools().await?)?;
    let (input, output) = validators
        .get("symbols")
        .ok_or("candidate tool validators")?;
    let request = json!({"fqdn":"rift://symbol/typescript/index#open","include":["signatures","documentation"]});
    assert_validates(input, &request, "candidate request");
    let result = client
        .call_tool(tools_call_request("symbols", &request)?)
        .await?;
    assert_eq!(result.is_error, Some(false), "{result:?}");
    text_complete::assert_text_states("symbols", &result);
    let answer = result.structured_content.ok_or("candidate result")?;
    assert_validates(output, &answer, "candidate response");
    let entry = &answer["symbols"][0];
    let candidates = entry["candidates"].as_array().ok_or("candidate list")?;
    assert_eq!(candidates.len(), 1);
    let sources = candidates[0]["sources"].as_array().ok_or("source list")?;
    assert_eq!(sources.len(), 3);
    for source in sources {
        assert_candidate_source(&client, source).await?;
    }
    let owner = workspace_client::captured_seed(&client, "open", "index.ts").await?;
    let mut selected = workspace_client::symbol_source_request(&owner, "index.ts")?;
    selected["source"] = sources[0]["uri"].clone();
    selected["binding"] = json!({});
    selected["include"] = json!(["signatures", "documentation"]);
    assert_validates(input, &selected, "source and binding request");
    let result = client
        .call_tool(tools_call_request("symbols", &selected)?)
        .await?;
    assert_eq!(result.is_error, Some(false), "{result:?}");
    let selected_answer = result.structured_content.ok_or("selected candidate")?;
    assert_validates(output, &selected_answer, "selected candidate response");
    assert_eq!(
        selected_answer["symbols"][0]["candidates"][0]["sources"],
        json!([sources[0]])
    );
    for selection in [
        json!({"source":sources[0]["uri"],"binding":{"module":"other"}}),
        json!({"source":"rift://source?namespace=local&project=local&worktree=other&path=index.ts","binding":{}}),
    ] {
        let mut conflicting = selected.clone();
        conflicting
            .as_object_mut()
            .ok_or("request object")?
            .extend(selection.as_object().ok_or("selection")?.clone());
        let result = client
            .call_tool(tools_call_request("symbols", &conflicting)?)
            .await?;
        assert_eq!(result.is_error, Some(false));
        let refused = result.structured_content.ok_or("typed selection refusal")?;
        assert_validates(output, &refused, "selection refusal");
        assert_eq!(refused["symbols"][0]["outcome"], "unavailable");
        assert_eq!(refused["symbols"][0]["reason"], "selection");
    }
    for (name, count) in [("Merge", 1), ("Pair", 2), ("absent", 0)] {
        let request = json!({"fqdn":format!("rift://symbol/typescript/index#{name}")});
        let result = client
            .call_tool(tools_call_request("symbols", &request)?)
            .await?;
        let answer = result.structured_content.ok_or("candidate grouping")?;
        assert_validates(output, &answer, "candidate grouping response");
        assert_eq!(
            answer["symbols"][0]["candidates"]
                .as_array()
                .ok_or("candidates")?
                .len(),
            count
        );
        assert!(answer["symbols"][0].get("outcome").is_none());
    }
    client.cancel().await?;
    server_task.await?;
    Ok(())
}
