//! Proves the Streamable-HTTP serving core through live rmcp clients: token
//! policies, tool round trips, the stop route, the idle timeout, and shutdown.

use crate::hermetic_search;
use crate::workspace_client;

use workspace_client::{await_workspace_ready, failed_call};

use std::error::Error;
use std::fs;
use std::path::Path;
use std::time::Duration;

use rift_mcp::{HttpServer, TokenCheck, schema, serve_http};
use rift_protocol::error::{ErrorCode, RetryDirective};
use rift_protocol::lock::ProductIdentity;
use rmcp::ServiceExt as _;
use rmcp::model::CallToolRequestParams;
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::json;
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Bounds every shutdown wait so a hung server fails the test, not CI.
const STOP_DEADLINE: Duration = Duration::from_secs(10);

/// A server table whose worker count breaks its documented bound.
const INVALID_CONFIGURATION: &str = "[server]\nnum_workers = 0\n";

/// A `[server]` table at the shortest accepted idle span.
const SHORT_IDLE_CONFIGURATION: &str = r#"
[server]
idle_timeout = "1s"
"#;

/// A `[server]` table selecting a custom range, away from the default one.
const RANGED_PORT_CONFIGURATION: &str = r"
[server]
port_range = { min = 11500, max = 11510 }
";

/// A `[server]` table pinning one exact port.
const PINNED_PORT_CONFIGURATION: &str = r"
[server]
port = 11777
";

/// A loopback port the operating system assigned a moment ago and released.
///
/// Nextest runs each test in its own process, in parallel, so servers binding the first
/// free port of the default range hand ports between tests; each test serves on a port of
/// its own instead.
fn assigned_port() -> TestResult<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// One workspace whose `rift.toml` carries `configuration`. Without a configuration,
/// the `[server]` table pins an [`assigned_port`].
fn workspace_with(configuration: Option<&str>) -> TestResult<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    let configuration = match configuration {
        Some(configuration) => configuration.to_owned(),
        None => format!("[server]\nport = {}\n", assigned_port()?),
    };
    fs::write(
        directory.path().join("rift.toml"),
        format!("{}{configuration}", hermetic_search::HERMETIC_TABLES),
    )?;
    Ok(directory)
}

async fn served(root: &Path) -> TestResult<(CancellationToken, HttpServer)> {
    served_under(root, TokenCheck::Required).await
}

async fn served_under(
    root: &Path,
    check: TokenCheck,
) -> TestResult<(CancellationToken, HttpServer)> {
    crate::global_api::configure_empty(root)?;
    let shutdown = CancellationToken::new();
    let server = serve_http(root, shutdown.clone(), check).await?;
    Ok((shutdown, server))
}

fn mcp_url(server: &HttpServer) -> String {
    format!("http://127.0.0.1:{}/api/mcp", server.port())
}

fn stop_url(server: &HttpServer) -> String {
    format!("http://127.0.0.1:{}/api/stop", server.port())
}

async fn connected_client(server: &HttpServer) -> TestResult<RunningService<RoleClient, ()>> {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(mcp_url(server))
            .auth_header(server.token().to_owned()),
    );
    Ok(().serve(transport).await?)
}

fn arguments(value: &serde_json::Value) -> TestResult<serde_json::Map<String, serde_json::Value>> {
    value
        .as_object()
        .cloned()
        .ok_or_else(|| "tool arguments must be an object".into())
}

async fn beacon_lookup(client: &RunningService<RoleClient, ()>) -> TestResult<serde_json::Value> {
    let served = client
        .call_tool(
            CallToolRequestParams::new("search")
                .with_arguments(arguments(&json!({"query": "SELECT ?symbol ?name { ?symbol a :Symbol; :name 'beacon' . BIND('beacon' AS ?name) }"}))?),
        )
        .await?;
    served
        .structured_content
        .ok_or_else(|| "structured content must be served".into())
}

fn advertised_identity(client: &RunningService<RoleClient, ()>) -> TestResult<ProductIdentity> {
    let peer_info = client
        .peer_info()
        .ok_or("initialize must advertise server information")?;
    let initialize = serde_json::to_value(peer_info)?;
    Ok(serde_json::from_value(
        initialize["_meta"]["sh.volar/rift"].clone(),
    )?)
}

async fn stopped_within_deadline(server: HttpServer) -> TestResult {
    let (_deadline, stopped) = tokio::time::timeout(STOP_DEADLINE, server.stopped(STOP_DEADLINE))
        .await
        .map_err(|_elapsed| format!("server must stop within {STOP_DEADLINE:?}"))?;
    stopped?;
    Ok(())
}

#[tokio::test]
async fn serves_tools_and_stops_on_external_cancel() -> TestResult {
    let directory = workspace_with(None)?;
    let (shutdown, server) = served(directory.path()).await?;
    let client = connected_client(&server).await?;
    await_workspace_ready(&client).await?;

    let identity = advertised_identity(&client)?;
    assert_eq!(
        identity.version,
        env!("CARGO_PKG_VERSION"),
        "a server started through the library names no checkout, only the package version"
    );

    let listing = client.list_tools(None).await?;
    let names: Vec<&str> = listing
        .tools
        .iter()
        .map(|tool| tool.name.as_ref())
        .collect();
    assert_eq!(names.len(), 7, "the surface contains exactly seven tools");
    for expected in [
        "change", "edges", "feedback", "flows", "search", "sources", "symbols",
    ] {
        assert!(
            names.contains(&expected),
            "{expected} missing from {names:?}"
        );
    }

    let lookup = beacon_lookup(&client).await?;
    assert_eq!(
        lookup["answer"]["bindings"][0]["name"]["value"],
        json!("beacon")
    );

    fs::write(
        directory.path().join("lib.rs"),
        "pub fn beacon() {}\npub fn lantern() {}\n",
    )?;

    let lantern = client
        .call_tool(
            CallToolRequestParams::new("search")
                .with_arguments(arguments(&json!({"query": "SELECT ?symbol ?name { ?symbol a :Symbol; :name 'lantern' . BIND('lantern' AS ?name) }"}))?),
        )
        .await?
        .structured_content
        .ok_or("search must return structured content")?;
    assert_eq!(
        lantern["answer"]["bindings"][0]["name"]["value"],
        json!("lantern")
    );

    client.cancel().await?;
    shutdown.cancel();
    stopped_within_deadline(server).await
}

#[tokio::test]
async fn wrong_or_missing_bearer_is_refused_with_the_scheme() -> TestResult {
    let directory = workspace_with(None)?;
    let (shutdown, server) = served(directory.path()).await?;
    let http = reqwest::Client::new();

    let wrong_token = http
        .post(mcp_url(&server))
        .header("Authorization", "Bearer not-the-minted-token")
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await?;
    assert_eq!(wrong_token.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        wrong_token
            .headers()
            .get("WWW-Authenticate")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer")
    );

    let missing_header = http
        .post(mcp_url(&server))
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await?;
    assert_eq!(missing_header.status(), reqwest::StatusCode::UNAUTHORIZED);

    let unauthorized_stop = http.post(stop_url(&server)).send().await?;
    assert_eq!(
        unauthorized_stop.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "the stop route must sit behind the same bearer gate"
    );

    shutdown.cancel();
    stopped_within_deadline(server).await
}

/// The MCP conformance runner addresses a server by URL alone and sends no
/// `Authorization` header, so a skipped token check has to answer a bare
/// request; the default still refuses it.
#[tokio::test]
async fn a_skipped_token_check_serves_a_request_the_default_refuses() -> TestResult {
    let directory = workspace_with(None)?;
    let (shutdown, server) = served_under(directory.path(), TokenCheck::Skipped).await?;
    let http = reqwest::Client::new();

    let unauthenticated = http
        .post(mcp_url(&server))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
        .send()
        .await?;
    assert_eq!(unauthenticated.status(), reqwest::StatusCode::OK);

    shutdown.cancel();
    stopped_within_deadline(server).await?;

    let checked_directory = workspace_with(None)?;
    let (shutdown, checked) = served(checked_directory.path()).await?;
    let refused = http
        .post(mcp_url(&checked))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
        .send()
        .await?;
    assert_eq!(refused.status(), reqwest::StatusCode::UNAUTHORIZED);

    shutdown.cancel();
    stopped_within_deadline(checked).await
}

/// A transport refusal, such as a missing `Accept` or a missing `Content-Type`, answers
/// `application/problem+json` carrying its status and the refusal's text as `detail`; a body
/// that is not JSON answers `400` with a JSON-RPC parse error, which keeps its own media type.
#[tokio::test]
async fn transport_refusals_answer_problem_details() -> TestResult {
    let directory = workspace_with(None)?;
    let (shutdown, server) = served_under(directory.path(), TokenCheck::Skipped).await?;
    let http = reqwest::Client::new();
    let both = "application/json, text/event-stream";
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    for (content_type, accept, body, status, detail) in [
        (
            Some("application/json"),
            None,
            ping,
            reqwest::StatusCode::NOT_ACCEPTABLE,
            "text/event-stream",
        ),
        (
            None,
            Some(both),
            ping,
            reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type",
        ),
    ] {
        let mut request = http.post(mcp_url(&server)).body(body);
        if let Some(content_type) = content_type {
            request = request.header("Content-Type", content_type);
        }
        if let Some(accept) = accept {
            request = request.header("Accept", accept);
        }
        let response = request.send().await?;
        assert_eq!(response.status(), status);
        assert_eq!(
            response
                .headers()
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("application/problem+json")
        );
        let problem: serde_json::Value = response.json().await?;
        assert_eq!(problem["status"], json!(status.as_u16()));
        assert_eq!(problem["type"], json!("about:blank"));
        let text = problem["detail"].as_str().unwrap_or_default();
        assert!(text.contains(detail), "{problem}");
    }

    let malformed = http
        .post(mcp_url(&server))
        .header("Content-Type", "application/json")
        .header("Accept", both)
        .body("{bad")
        .send()
        .await?;
    assert_eq!(malformed.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        malformed
            .headers()
            .get("Content-Type")
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    let parse_error: serde_json::Value = malformed.json().await?;
    assert_eq!(parse_error["error"]["code"], json!(-32700), "{parse_error}");
    assert_eq!(parse_error["id"], json!(null), "{parse_error}");

    let answered = http
        .post(mcp_url(&server))
        .header("Content-Type", "application/json")
        .header("Accept", both)
        .body(ping)
        .send()
        .await?;
    assert_eq!(answered.status(), reqwest::StatusCode::OK);
    assert_eq!(
        answered
            .headers()
            .get("Content-Type")
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );

    shutdown.cancel();
    stopped_within_deadline(server).await
}

#[tokio::test]
async fn authorized_stop_route_stops_the_server() -> TestResult {
    let directory = workspace_with(None)?;
    let (_shutdown, server) = served(directory.path()).await?;
    let stop_url = stop_url(&server);
    let authorization = format!("Bearer {}", server.token());
    let http = reqwest::Client::new();

    let accepted = http
        .post(&stop_url)
        .header("Authorization", &authorization)
        .send()
        .await?;
    assert_eq!(accepted.status(), reqwest::StatusCode::ACCEPTED);
    assert!(accepted.bytes().await?.is_empty(), "stop answers empty");

    stopped_within_deadline(server).await?;

    // A stop after shutdown must not panic anything. The released port may
    // already carry another workspace's server, so no answer is asserted:
    // a refused connection and a foreign server's refusal are both fine.
    let _ = http
        .post(&stop_url)
        .header("Authorization", &authorization)
        .send()
        .await;
    Ok(())
}

#[tokio::test]
async fn idle_timeout_stops_a_quiet_server() -> TestResult {
    let directory = workspace_with(Some(SHORT_IDLE_CONFIGURATION))?;
    let (_shutdown, server) = served(directory.path()).await?;
    stopped_within_deadline(server).await
}

#[tokio::test]
async fn invalid_configuration_still_serves_typed_refusals() -> TestResult {
    let directory = workspace_with(Some(INVALID_CONFIGURATION))?;
    let (shutdown, server) = served(directory.path()).await?;
    let client = connected_client(&server).await?;

    let failure = failed_call(
        client
            .call_tool(
                CallToolRequestParams::new("search")
                    .with_arguments(arguments(&json!({"query": "SELECT ?symbol ?name { ?symbol a :Symbol; :name 'beacon' . BIND('beacon' AS ?name) }"}))?),
            )
            .await,
    )?;
    assert_eq!(failure.code, ErrorCode::ConfigurationInvalid);
    assert_eq!(failure.retry, RetryDirective::OperatorAction);

    client.cancel().await?;
    shutdown.cancel();
    stopped_within_deadline(server).await
}

#[tokio::test]
async fn two_concurrent_clients_are_both_served() -> TestResult {
    let directory = workspace_with(None)?;
    let (shutdown, server) = served(directory.path()).await?;
    let first = connected_client(&server).await?;
    await_workspace_ready(&first).await?;
    let second = connected_client(&server).await?;

    let (first_lookup, second_lookup) = tokio::join!(beacon_lookup(&first), beacon_lookup(&second));
    assert_eq!(
        first_lookup?["answer"]["bindings"][0]["name"]["value"],
        json!("beacon")
    );
    assert_eq!(
        second_lookup?["answer"]["bindings"][0]["name"]["value"],
        json!("beacon")
    );

    first.cancel().await?;
    second.cancel().await?;
    shutdown.cancel();
    stopped_within_deadline(server).await
}

#[tokio::test]
async fn configured_port_selection_is_honored() -> TestResult {
    let ranged = workspace_with(Some(RANGED_PORT_CONFIGURATION))?;
    let (shutdown, server) = served(ranged.path()).await?;
    assert!(
        (11_500..=11_510).contains(&server.port()),
        "a configured range must bound the bind, got port {}",
        server.port()
    );
    shutdown.cancel();
    stopped_within_deadline(server).await?;

    let pinned = workspace_with(Some(PINNED_PORT_CONFIGURATION))?;
    let (shutdown, server) = served(pinned.path()).await?;
    assert_eq!(
        server.port(),
        11_777,
        "a pinned port must be the bound port"
    );
    shutdown.cancel();
    stopped_within_deadline(server).await
}

#[tokio::test]
async fn foreign_host_and_origin_are_refused_at_the_boundary() -> TestResult {
    let directory = workspace_with(None)?;
    let (shutdown, server) = served(directory.path()).await?;
    let http = reqwest::Client::new();

    let forged_host = http
        .post(stop_url(&server))
        .header(reqwest::header::HOST, "rift.example:12345")
        .bearer_auth(server.token())
        .send()
        .await?;
    assert_eq!(forged_host.status(), reqwest::StatusCode::BAD_REQUEST);

    let forged_origin = http
        .post(stop_url(&server))
        .header(reqwest::header::ORIGIN, "http://rift.example")
        .bearer_auth(server.token())
        .send()
        .await?;
    assert_eq!(forged_origin.status(), reqwest::StatusCode::BAD_REQUEST);

    let loopback_origin = http
        .post(stop_url(&server))
        .header(reqwest::header::ORIGIN, "http://127.0.0.1:5500")
        .bearer_auth(server.token())
        .send()
        .await?;
    assert_eq!(loopback_origin.status(), reqwest::StatusCode::ACCEPTED);
    shutdown.cancel();
    stopped_within_deadline(server).await
}

/// A `tools/list` request at revision 2026-07-28, its `_meta` naming the revision.
const MODERN_TOOLS_LIST: &str = r#"{"jsonrpc":"2.0","id":7,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"agent-a","version":"1.0.0"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#;

/// A POST of `MODERN_TOOLS_LIST` to the MCP route with the token and the media types set;
/// each case adds the request headers it checks.
fn modern_tools_list(
    http: &reqwest::Client,
    server: &HttpServer,
    headers: &[(&'static str, &'static str)],
) -> reqwest::RequestBuilder {
    let mut request = http
        .post(mcp_url(server))
        .bearer_auth(server.token())
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(MODERN_TOOLS_LIST);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request
}

/// The request headers rmcp checks at revision 2026-07-28: a request whose `_meta` names
/// the revision needs `MCP-Protocol-Version`, and a request that carries the header needs an
/// `Mcp-Method` matching its body. Each refusal answers `400` with the JSON-RPC `-32020`
/// error for the same request id; the request with both headers is served.
#[tokio::test]
async fn modern_request_headers_are_checked_on_the_wire() -> TestResult {
    let directory = workspace_with(None)?;
    let (shutdown, server) = served(directory.path()).await?;
    let http = reqwest::Client::new();
    for (headers, detail) in [
        (&[][..], "MCP-Protocol-Version"),
        (&[("MCP-Protocol-Version", "2026-07-28")][..], "Mcp-Method"),
        (
            &[
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "tools/call"),
            ][..],
            "Mcp-Method",
        ),
    ] {
        let refused = modern_tools_list(&http, &server, headers).send().await?;
        assert_eq!(
            refused.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{headers:?}"
        );
        let answer: serde_json::Value = refused.json().await?;
        assert_eq!(answer["id"], json!(7), "{answer}");
        assert_eq!(answer["error"]["code"], json!(-32020), "{answer}");
        let message = answer["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(detail), "{answer}");
    }

    let served_list = modern_tools_list(
        &http,
        &server,
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/list"),
        ],
    )
    .send()
    .await?;
    assert_eq!(served_list.status(), reqwest::StatusCode::OK);
    let answer: serde_json::Value = served_list.json().await?;
    assert_eq!(
        answer["result"]["resultType"],
        json!("complete"),
        "{answer}"
    );
    assert_eq!(
        answer["result"]["_meta"]["io.modelcontextprotocol/serverInfo"],
        json!({"name": "rift", "version": env!("CARGO_PKG_VERSION")}),
        "{answer}"
    );
    assert_eq!(answer["result"]["ttlMs"], json!(3_600_000), "{answer}");
    assert_eq!(answer["result"]["cacheScope"], json!("public"), "{answer}");
    shutdown.cancel();
    stopped_within_deadline(server).await
}

/// A foreign `Origin` on the MCP route is refused before rmcp reads the request, even when
/// every MCP header is right; a loopback `Origin` on the same request is served.
#[tokio::test]
async fn foreign_origin_is_refused_on_the_mcp_route() -> TestResult {
    let directory = workspace_with(None)?;
    let (shutdown, server) = served(directory.path()).await?;
    let http = reqwest::Client::new();
    let headers = [
        ("MCP-Protocol-Version", "2026-07-28"),
        ("Mcp-Method", "tools/list"),
    ];

    let forged_origin = modern_tools_list(&http, &server, &headers)
        .header(reqwest::header::ORIGIN, "http://rift.example")
        .send()
        .await?;
    assert_eq!(forged_origin.status(), reqwest::StatusCode::BAD_REQUEST);
    let detail = forged_origin.text().await?;
    assert!(detail.contains("Origin"), "{detail}");

    let loopback_origin = modern_tools_list(&http, &server, &headers)
        .header(reqwest::header::ORIGIN, "http://localhost:5500")
        .send()
        .await?;
    assert_eq!(loopback_origin.status(), reqwest::StatusCode::OK);
    shutdown.cancel();
    stopped_within_deadline(server).await
}

#[tokio::test]
async fn http_tools_list_preserves_object_output_unions() -> TestResult {
    let directory = workspace_with(None)?;
    let (shutdown, server) = served(directory.path()).await?;
    let client = connected_client(&server).await?;
    let listing = client.list_tools(None).await?;
    let exported = schema::tool_listing();
    let mut names = listing
        .tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        [
            "change", "edges", "feedback", "flows", "search", "sources", "symbols"
        ]
    );
    for tool in &listing.tools {
        let output = tool
            .output_schema
            .as_deref()
            .ok_or("output schema missing")?;
        assert_eq!(output.get("type"), Some(&json!("object")), "{}", tool.name);
        let expected = exported
            .iter()
            .find(|entry| entry.name == tool.name)
            .ok_or("exported tool missing")?;
        assert_eq!(tool.output_schema, expected.output_schema);
    }
    client.cancel().await?;
    shutdown.cancel();
    stopped_within_deadline(server).await
}
