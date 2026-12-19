//! The served tool failures, read as completed error results through a live
//! client. Registry-wire agreement needs no test here: the registry composes
//! the wire `ErrorCode` enum directly, so the two cannot name different code
//! sets.

use crate::hermetic_search;
use crate::workspace_client;

use std::error::Error;
use std::fs;

use rift_index::WorkspaceIndexLimits;
use rift_mcp::RiftMcp;
use rift_protocol::error::{ErrorCode, RetryDirective};
use rmcp::ServiceExt as _;
use rmcp::model::{CallToolRequestParams, PaginatedRequestParams};
use serde_json::json;
use workspace_client::{ToolFailure, failed_call, query};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const FLOW_ENTRY: &str = "rift://symbol/javascript/flow#entry";
const FLOW_FINISH: &str = "rift://symbol/javascript/flow#finish";

#[tokio::test]
async fn list_methods_refuse_unknown_cursors() -> TestResult {
    let (_directory, client, task) = workspace_client::served_workspace(&[], None).await?;
    for cursor in ["x", ""] {
        let page = Some(PaginatedRequestParams::default().with_cursor(Some(cursor.to_owned())));
        let results = [
            (
                "tools/list",
                client.list_tools(page.clone()).await.map(|_| ()),
            ),
            (
                "resources/list",
                client.list_resources(page.clone()).await.map(|_| ()),
            ),
            (
                "resources/templates/list",
                client
                    .list_resource_templates(page.clone())
                    .await
                    .map(|_| ()),
            ),
            ("skills/list", client.list_skills(page).await.map(|_| ())),
        ];
        for (method, result) in results {
            let refused = result.expect_err("the server issued no list cursor");
            let rmcp::ServiceError::McpError(error) = refused else {
                return Err(format!("{method}: expected MCP error: {refused:?}").into());
            };
            assert_eq!(
                error.code,
                rmcp::model::ErrorCode::INVALID_PARAMS,
                "{method}"
            );
        }
    }
    client.list_tools(None).await?;
    client
        .list_resources(Some(PaginatedRequestParams::default()))
        .await?;
    client.list_resource_templates(None).await?;
    client.list_skills(None).await?;
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn operating_failure_outside_tool_calls_keeps_typed_data() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = directory.path().join("workspace");
    fs::create_dir(&workspace)?;
    fs::write(
        workspace.join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    let (client, task) = workspace_client::served_root(&workspace).await?;
    fs::rename(&workspace, directory.path().join("removed"))?;

    let refused = client
        .read_resource(rmcp::model::ReadResourceRequestParams::new("rift://map"))
        .await
        .expect_err("a removed workspace root must refuse resource reads");
    let rmcp::ServiceError::McpError(error) = refused else {
        return Err(format!("expected MCP error: {refused:?}").into());
    };
    assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    let data = error
        .data
        .ok_or("operating failure must carry typed data")?;
    let expected = json!({
        "code": "resource_not_found",
        "message": format!(
            "requested source path does not exist: {}; search or list first, then retry with a path that answer returned",
            workspace.display(),
        ),
        "retry": "never",
        "phase": "read",
    });
    assert_eq!(data, expected);
    let typed: rift_protocol::error::ErrorData = serde_json::from_value(data)?;
    assert_eq!(typed.code, ErrorCode::ResourceNotFound);
    assert_eq!(typed.retry, RetryDirective::Never);
    assert_eq!(typed.phase, rift_protocol::error::ErrorPhase::Read);
    client.cancel().await?;
    task.await?;
    Ok(())
}

async fn served_flow_workspace() -> TestResult<workspace_client::ServedWorkspace> {
    workspace_client::served_workspace(
        &[
            (
                "flow.mjs",
                "export function entry() { finish(); }\nfunction finish() {}\n",
            ),
            ("other.mjs", "export function other() {}\n"),
        ],
        None,
    )
    .await
}

#[tokio::test]
async fn an_unknown_flow_endpoint_is_resource_not_found() -> TestResult {
    let (_directory, client, task) = served_flow_workspace().await?;
    workspace_client::captured_seed(&client, "entry", "flow.mjs").await?;
    let missing = "rift://symbol/javascript/flow#entr";
    for (from, to) in [(missing, FLOW_FINISH), (FLOW_ENTRY, missing)] {
        let failure = failed_call(
            client
                .call_tool(workspace_client::tool_request(
                    "flows",
                    &json!({"from": from, "to": to}),
                ))
                .await,
        )?;
        assert_eq!(failure.code, ErrorCode::ResourceNotFound, "{failure:?}");
        assert_eq!(failure.retry, RetryDirective::Never, "{failure:?}");
        assert!(failure.text.contains(missing), "{failure:?}");
        assert!(failure.text.contains("Closest:"), "{failure:?}");
        assert!(failure.text.contains(FLOW_ENTRY), "{failure:?}");
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_source_outside_the_symbol_is_invalid_request() -> TestResult {
    let (_directory, client, task) = served_flow_workspace().await?;
    workspace_client::captured_seed(&client, "entry", "flow.mjs").await?;
    workspace_client::captured_seed(&client, "other", "other.mjs").await?;
    let source = "rift://source?namespace=local&path=other.mjs";
    for tool in ["symbols", "edges"] {
        let failure = failed_call(
            client
                .call_tool(workspace_client::tool_request(
                    tool,
                    &json!({"fqdn": FLOW_ENTRY, "source": source}),
                ))
                .await,
        )?;
        assert_eq!(failure.code, ErrorCode::InvalidRequest, "{failure:?}");
        assert_eq!(failure.retry, RetryDirective::Never, "{failure:?}");
        assert!(failure.text.contains("other.mjs"), "{failure:?}");
        assert!(failure.text.contains(FLOW_ENTRY), "{failure:?}");
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn an_oversized_flow_max_results_is_limit_exceeded() -> TestResult {
    let (_directory, client, task) = served_flow_workspace().await?;
    let failure = failed_call(
        client
            .call_tool(workspace_client::tool_request(
                "flows",
                &json!({
                    "from": FLOW_ENTRY,
                    "to": FLOW_FINISH,
                    "max_results": rift_protocol::mcp_flows::FLOWS_MAX_RESULTS + 1,
                }),
            ))
            .await,
    )?;
    assert_eq!(failure.code, ErrorCode::LimitExceeded, "{failure:?}");
    assert_eq!(failure.retry, RetryDirective::Never, "{failure:?}");
    assert!(failure.text.contains("lower `max_results`"), "{failure:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_failed_flow_read_is_temporarily_unavailable() -> TestResult {
    use crate::global_api::{FixtureOptions, GlobalFixture};
    use rift_protocol::symbol_read::SymbolUnavailableReason;

    let fixture = GlobalFixture::start_with(FixtureOptions {
        flows_unavailable: Some(SymbolUnavailableReason::ReadFailed),
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = '{}'\nattempts = 1\n",
        fixture.endpoint,
    );
    let (_directory, client, task) =
        workspace_client::served_workspace(&[], Some(configuration)).await?;
    let failure = failed_call(
        client
            .call_tool(workspace_client::tool_request(
                "flows",
                &json!({
                    "from": "rift://symbol/rust/demo#helper_beacon",
                    "to": "rift://symbol/rust/demo#beacon",
                    "context": {"kind": "package", "manager": "cargo", "registry": "crates.io", "name": "demo"},
                    "revision": "rift://revision/cargo/demo@1.0.0",
                }),
            ))
            .await,
    )?;
    assert_eq!(
        failure.code,
        ErrorCode::TemporarilyUnavailable,
        "{failure:?}"
    );
    assert_eq!(failure.retry, RetryDirective::SameRequest, "{failure:?}");
    assert!(
        failure
            .text
            .contains("resend the same request after a short delay"),
        "{failure:?}"
    );
    assert!(
        fixture
            .requests()
            .await
            .iter()
            .any(|request| request.uri.ends_with("/v1/flows")),
        "the read reaches the flows endpoint"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn served_tool_failures_are_completed_error_results() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    fs::write(
        directory.path().join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    crate::global_api::configure_empty(directory.path())?;
    let server = RiftMcp::build(directory.path(), WorkspaceIndexLimits::default()).await?;
    let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
    let server_task = tokio::spawn(async move {
        let service = server
            .serve(server_transport)
            .await
            .expect("server must initialize");
        service.waiting().await.expect("server must stop cleanly");
    });
    let client = ().serve(client_transport).await?;
    workspace_client::await_workspace_ready(&client).await?;
    let ready = query::retrieval(&serde_json::from_value(json!({ "query": "beacon" }))?)?;
    workspace_client::query_after_population(&client, &ready).await?;

    let failing_requests = [
        ("search", json!({ "query": "" })),
        (
            "search",
            serde_json::to_value(query::retrieval(&serde_json::from_value(json!({
                "query": "beacon", "paths": { "include": ["[unclosed"] }
            }))?)?)?,
        ),
        ("symbols", json!({ "name": "beacon", "max_results": 0 })),
        ("symbols", json!({ "path": "missing.rs", "position": 0 })),
        (
            "symbols",
            json!({ "name": "beacon", "include": {"history": true} }),
        ),
        (
            "symbols",
            json!({ "name": "beacon", "revision": "rift://revision/git/main" }),
        ),
        (
            "search",
            serde_json::to_value(query::retrieval(&serde_json::from_value(json!({
                "query": "beacon", "revision": "rift://revision/git/main"
            }))?)?)?,
        ),
        (
            "symbols",
            json!({ "path": "lib.rs", "position": 0, "revision": "rift://revision/git/HEAD~1" }),
        ),
    ];
    for (tool, request) in failing_requests {
        let arguments = request
            .as_object()
            .cloned()
            .ok_or("request must be an object")?;
        let failure = failed_call(
            client
                .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
                .await,
        )
        .map_err(|error| format!("{tool} request {request}: {error}"))?;
        assert!(
            !failure.message.is_empty(),
            "{tool} failure message must not be empty: {}",
            failure.text
        );
    }

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// One tool call expected to complete with an error result, returning its facts.
async fn failing_tool_error(
    root: &std::path::Path,
    tool: &'static str,
    request: serde_json::Value,
) -> TestResult<ToolFailure> {
    crate::global_api::configure_empty(root)?;
    let server = RiftMcp::build(root, WorkspaceIndexLimits::default()).await?;
    let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
    let server_task = tokio::spawn(async move {
        let service = server
            .serve(server_transport)
            .await
            .expect("server must initialize");
        service.waiting().await.expect("server must stop cleanly");
    });
    let client = ().serve(client_transport).await?;
    let arguments = request
        .as_object()
        .cloned()
        .ok_or("request must be an object")?;
    let outcome = client
        .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
        .await;
    client.cancel().await?;
    server_task.await?;
    failed_call(outcome)
}

/// Discovers the fixture's symbol before testing the exact read surface.
async fn observed_symbol_call(
    root: &std::path::Path,
    mut request: serde_json::Value,
) -> TestResult<rmcp::model::CallToolResult> {
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"history-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n",
    )?;
    let (client, server_task) = workspace_client::served_root(root).await?;
    let id = workspace_client::captured_seed(&client, "beacon", "lib.rs").await?;
    let internal = rift_protocol::identity::SymbolAddress::parse(&id)?;
    request["fqdn"] = serde_json::to_value(rift_protocol::identity::SymbolAddress::new(
        &internal.language(),
        &internal.path(),
    )?)?;
    let outcome = client
        .call_tool(workspace_client::tool_request("symbols", &request))
        .await;
    client.cancel().await?;
    server_task.await?;
    Ok(outcome?)
}

async fn failing_observed_symbol_error(
    root: &std::path::Path,
    request: serde_json::Value,
) -> TestResult<ToolFailure> {
    let result = observed_symbol_call(root, request).await?;
    workspace_client::tool_failure(&result)
}

async fn assert_symbol_found(root: &std::path::Path) -> TestResult {
    let result = observed_symbol_call(root, json!({})).await?;
    assert_eq!(result.is_error, Some(false), "{result:?}");
    let answer = result.structured_content.ok_or("found symbol absent")?;
    let answer = &answer["symbols"][0];
    assert!(
        answer["candidates"][0]["symbol"]["fqdn"].is_string(),
        "{answer}"
    );
    assert!(
        !answer["candidates"][0]["sources"]
            .as_array()
            .ok_or("candidate sources")?
            .is_empty(),
        "{answer}"
    );
    Ok(())
}

#[tokio::test]
async fn revision_read_without_a_repository_names_the_remedy() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    fs::write(
        directory.path().join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    let failure = failing_observed_symbol_error(
        directory.path(),
        json!({ "revision": "rift://revision/git/main" }),
    )
    .await?;
    assert_eq!(failure.code, ErrorCode::CapabilityUnavailable);
    assert_eq!(failure.retry, RetryDirective::OperatorAction);
    let message = &failure.message;
    assert!(
        message.contains("requires a git repository - run `git init`, or omit `revision`"),
        "the refusal must name the remedy: {message}"
    );
    Ok(())
}

#[tokio::test]
async fn symbol_without_a_repository_keeps_the_found_candidates() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    fs::write(
        directory.path().join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    assert_symbol_found(directory.path()).await
}

/// The symbol request accepts typed section sets and refuses the former boolean map.
#[tokio::test]
async fn symbol_include_refuses_the_former_boolean_map() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    fs::write(
        directory.path().join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    let failure =
        failing_observed_symbol_error(directory.path(), json!({ "include": {"source": true} }))
            .await?;
    assert_eq!(failure.code, ErrorCode::InvalidRequest);
    assert_eq!(failure.retry, RetryDirective::Never);
    let message = &failure.message;
    assert!(
        message.contains("include"),
        "the refusal must name the field: {message}"
    );
    assert!(
        !failure.text.contains("rift.mcp.parameter_invalid"),
        "the refusal text keeps internal identity in client metadata: {}",
        failure.text
    );
    Ok(())
}

#[tokio::test]
async fn symbol_history_disabled_keeps_the_found_candidates() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    fs::write(
        directory.path().join("rift.toml"),
        format!(
            "{}[providers.history]\nenabled = false\n",
            hermetic_search::HERMETIC_TABLES
        ),
    )?;
    assert_symbol_found(directory.path()).await
}

#[tokio::test]
async fn revision_read_with_history_disabled_is_refused() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    fs::write(
        directory.path().join("rift.toml"),
        format!(
            "{}[providers.history]\nenabled = false\n",
            hermetic_search::HERMETIC_TABLES
        ),
    )?;
    let failure = failing_observed_symbol_error(
        directory.path(),
        json!({ "revision": "rift://revision/git/main" }),
    )
    .await?;
    assert_eq!(failure.code, ErrorCode::CapabilityUnavailable);
    let message = &failure.message;
    assert!(
        message.contains("providers.history disabled"),
        "the refusal must name the disabling configuration: {message}"
    );
    Ok(())
}

/// The SPARQL parser refuses a quote that opens and never closes. The refusal reaches the
/// caller as `invalid_request` with the syntax error's position.
#[tokio::test]
async fn an_unterminated_quote_refuses_the_search_with_a_position() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    fs::write(
        directory.path().join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    let failure = failing_tool_error(
        directory.path(),
        "search",
        json!({ "query": "ASK { ?symbol :name \"beacon }" }),
    )
    .await?;
    assert_eq!(failure.code, ErrorCode::InvalidRequest);
    assert_eq!(failure.retry, RetryDirective::Never);
    let message = &failure.message;
    assert!(
        message.contains("SPARQL query does not parse") && message.contains("line 1"),
        "the refusal must name the query syntax error and its position: {message}"
    );
    Ok(())
}

#[tokio::test]
async fn a_non_string_query_refuses_the_search_with_registered_identity() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    fs::write(
        directory.path().join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    let failure = failing_tool_error(directory.path(), "search", json!({ "query": 42 })).await?;
    assert!(
        failure.message.contains("field query"),
        "the refusal must name the parameter at fault: {failure:?}"
    );
    assert!(
        !failure.text.contains("rift.mcp.parameter_invalid"),
        "the refusal text keeps internal identity in client metadata: {}",
        failure.text
    );
    Ok(())
}

#[tokio::test]
async fn package_and_runtime_pages_are_checked_before_release_selection() -> TestResult {
    use crate::global_api::{FixtureOptions, GlobalFixture};
    use rift_protocol::symbol_read::SYMBOL_MAX_RESULTS;

    let fixture = GlobalFixture::start_with(FixtureOptions::default()).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = '{}'\nattempts = 1\n",
        fixture.endpoint,
    );
    let (_directory, client, task) =
        workspace_client::served_workspace(&[], Some(configuration)).await?;
    let selections = [
        json!({
            "fqdn": "rift://symbol/rust/demo#beacon",
            "context": {"kind": "package", "manager": "cargo", "registry": "crates.io", "name": "demo"},
            "revision": "rift://revision/cargo/demo@1.0.0",
        }),
        json!({
            "fqdn": "rift://symbol/python/os#getcwd",
            "context": {"kind": "runtime", "runtime": "cpython"},
            "revision": "rift://revision/stdlib/cpython@3.12.9",
        }),
    ];
    for tool in ["symbols", "edges"] {
        for selection in &selections {
            for (field, value, code, text) in [
                ("page", 0, ErrorCode::InvalidRequest, "pages start at 1"),
                (
                    "max_results",
                    0,
                    ErrorCode::InvalidRequest,
                    "a page lists 1 to",
                ),
                (
                    "max_results",
                    SYMBOL_MAX_RESULTS + 1,
                    ErrorCode::LimitExceeded,
                    "lower `max_results`",
                ),
            ] {
                let mut request = selection.clone();
                request[field] = json!(value);
                let failure = failed_call(
                    client
                        .call_tool(workspace_client::tool_request(tool, &request))
                        .await,
                )?;
                assert_eq!(failure.code, code, "{tool} {field} {value}: {failure:?}");
                assert!(failure.text.contains(text), "{tool} {field}: {failure:?}");
            }
        }
    }
    assert!(
        !fixture
            .requests()
            .await
            .iter()
            .any(|request| request.uri.contains("symbols") || request.uri.contains("edges")),
        "a refused page reads no release"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn an_endpoint_with_nothing_close_lists_no_closest_names() -> TestResult {
    let (_directory, client, task) = served_flow_workspace().await?;
    workspace_client::captured_seed(&client, "entry", "flow.mjs").await?;
    for (from, missing) in [
        (
            "rift://source?namespace=local&path=zzz.mjs",
            "rift://source?namespace=local&path=zzz.mjs",
        ),
        (
            "rift://symbol/javascript/absent#entry",
            "rift://symbol/javascript/absent#entry",
        ),
    ] {
        let failure = failed_call(
            client
                .call_tool(workspace_client::tool_request(
                    "flows",
                    &json!({"from": from, "to": FLOW_FINISH}),
                ))
                .await,
        )?;
        assert_eq!(failure.code, ErrorCode::ResourceNotFound, "{failure:?}");
        assert!(failure.text.contains(missing), "{failure:?}");
        assert!(!failure.text.contains("Closest"), "{failure:?}");
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}
