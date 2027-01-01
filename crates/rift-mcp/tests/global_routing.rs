//! Global package routing through served `symbols` and `search` reads: the project hits
//! come from the served snapshot, the package hits from a fixture global API, and every
//! context entry no public registry serves has a typed warning in the server log.

use crate::fake_engine;

use crate::announced_work;
use crate::global_api;
use crate::workspace_client;

use std::{fs, time::Duration};

use axum::http::StatusCode;
use global_api::{
    BODY_MATCH_QUERY, COLLECTED_UNIT, EdgeFixture, FixtureOptions, GlobalFixture, Hold,
    SymbolFixture,
};
use rift_protocol::error::ErrorCode;
use rmcp::model::ReadResourceRequestParams;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use workspace_client::{
    ReadDiagnostics, ServedWorkspace, TestResult, call_retrying_acceptance, failed_call,
    served_workspace, tool_request,
};

const LOCK_WITH_HELPER: &str = "version = 4\n\n[[package]]\nname = \"helper\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\ndependencies = [\n \"helper\",\n]\n";

fn package_context() -> Value {
    json!("package=pkg:cargo/demo@1.0.0")
}

/// A served workspace whose manifest depends on `helper` by a path outside it.
struct DependentWorkspace {
    /// Held for the life of the server: the directory the path dependency names.
    _helper: tempfile::TempDir,
    served: ServedWorkspace,
}

async fn served_dependent_workspace(configuration: Option<&str>) -> TestResult<DependentWorkspace> {
    let helper = tempfile::tempdir()?;
    let manifest = format!(
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nhelper = {{ path = '{}' }}\n",
        helper.path().display()
    );
    let served = served_workspace(
        &[
            ("Cargo.toml", manifest.as_str()),
            ("Cargo.lock", LOCK_WITH_HELPER),
            (
                "src/lib.rs",
                "pub fn local_beacon() {}\npub fn beacon() {}\n",
            ),
        ],
        configuration.map(str::to_owned),
    )
    .await?;
    Ok(DependentWorkspace {
        _helper: helper,
        served,
    })
}

async fn call_tool(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &'static str,
    args: Value,
) -> TestResult<Value> {
    let producer = if name == "search" {
        "search_retrieval"
    } else {
        name
    };
    let result = client.call_tool(tool_request(producer, &args)).await?;
    let structured = result
        .structured_content
        .ok_or_else(|| format!("{name} must return structured content"))?;
    Ok(structured)
}

async fn search_symbols(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    args: Value,
) -> TestResult<Value> {
    call_tool(client, "search", args).await
}

/// The bytes of `beacon` in the collected `demo` release's `src/lib.rs`.
const BEACON_RANGE: std::ops::Range<u64> = 26..44;

/// The configured package list naming the collected `demo` release. The fixture tables
/// already open `[dependencies]`, so the list lands as an array of tables below it.
const DEMO_PACKAGE: &str = "[[dependencies.packages]]\nmanager = \"cargo\"\nregistry = \"crates.io\"\nname = \"demo\"\nversion = \"1.0.0\"\n";

/// The configured package list naming `demo`, an exact `absent` the fixture collection
/// lacks, and a `wanted` requirement it cannot resolve.
const THREE_PACKAGES: &str = "[[dependencies.packages]]\nmanager = \"cargo\"\nregistry = \"crates.io\"\nname = \"demo\"\nversion = \"1.0.0\"\n\n\
     [[dependencies.packages]]\nmanager = \"cargo\"\nregistry = \"crates.io\"\nname = \"absent\"\nversion = \"1.0.0\"\n\n\
     [[dependencies.packages]]\nmanager = \"cargo\"\nregistry = \"crates.io\"\nname = \"wanted\"\nrequirement = \"^1\"\n";

/// The `[global]` connect bound under which a refused loopback port still answers as
/// refused.
///
/// Windows answers a refused connect only after it resends the SYN, which takes about
/// two seconds on loopback; a shorter bound reports the refusal as a timeout there.
const REFUSAL_CONNECT_TIMEOUT: &str = "10s";
/// The `[global]` request bound above [`REFUSAL_CONNECT_TIMEOUT`].
const REFUSAL_REQUEST_TIMEOUT: &str = "20s";

#[tokio::test]
async fn refused_global_api_fails_the_whole_search() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"http://127.0.0.1:{port}/rift/rest\"\n\
         token_env = \"RIFT_TEST_GLOBAL_TOKEN\"\nattempts = 1\n\
         timeouts.request = \"{REFUSAL_REQUEST_TIMEOUT}\"\n\
         timeouts.connect = \"{REFUSAL_CONNECT_TIMEOUT}\"\n\n{DEMO_PACKAGE}"
    );
    let (_directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "pub fn local_beacon() {}\n"),
        ],
        Some(configuration),
    )
    .await?;
    let failure = failed_call(
        client
            .call_tool(tool_request(
                "search_retrieval",
                &json!({"query":"local_beacon", "scope":"global"}),
            ))
            .await,
    )?;
    assert_eq!(
        failure.code,
        ErrorCode::TemporarilyUnavailable,
        "{}",
        failure.text
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// What a read says that a request deadline of one second ended.
const UNFINISHED: &str = "reading the global index did not finish within 1000ms";

/// How long the fixture holds capability discovery. A server that ignored the one-second
/// request deadline could answer only after it, and one that honors the deadline answers
/// well before it, however slow the machine running the test.
const RESOLUTION_DELAY: Duration = Duration::from_secs(10);

#[tokio::test]
async fn request_deadline_bounds_global_capability_discovery() -> TestResult {
    let hold = Some(Hold::Capabilities(RESOLUTION_DELAY));
    let fixture = GlobalFixture::start_holding(SymbolFixture::Valid, hold).await?;
    let configuration = format!(
        "[server]\ntimeouts.search = \"1s\"\n\n\
         [global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"30s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let (_directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "pub fn local_beacon() {}\n"),
        ],
        Some(configuration),
    )
    .await?;
    let started = tokio::time::Instant::now();
    let failure = failed_call(
        client
            .call_tool(tool_request(
                "search_retrieval",
                &json!({"query":"local_beacon", "scope":"global"}),
            ))
            .await,
    )?;
    assert!(
        started.elapsed() < RESOLUTION_DELAY,
        "one deadline bounds capability discovery"
    );
    assert_eq!(
        failure.code,
        ErrorCode::TemporarilyUnavailable,
        "{}",
        failure.text
    );
    assert!(failure.text.contains(UNFINISHED), "{}", failure.text);
    assert_eq!(fixture.requests().await.len(), 1);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// How long the fixture holds a symbol or search page: past the one-second request
/// deadline, however slow the machine running the test.
const READ_DELAY: Duration = Duration::from_secs(10);

/// A held package read fails the whole request within its deadline.
#[tokio::test]
async fn request_deadline_bounds_the_remote_package_read() -> TestResult {
    let hold = Some(Hold::Read(READ_DELAY));
    let fixture = GlobalFixture::start_holding(SymbolFixture::Valid, hold).await?;
    let configuration = format!(
        "[server]\ntimeouts.search = \"1s\"\ntimeouts.edges = \"1s\"\n\n\
         [global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"30s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let symbol = global_api::collected_identity(SymbolFixture::Valid, "beacon");
    let mut single = package_edges_request(std::slice::from_ref(&symbol))?;
    single["symbol"] = single["symbol"][0].clone();
    let other = global_api::collected_identity(SymbolFixture::Valid, "helper_beacon");
    for (tool, args, key) in [
        (
            "search_retrieval",
            json!({"query": "beacon", "target": "symbol", "scope": "all"}),
            "server.timeouts.search",
        ),
        (
            "search_retrieval",
            json!({"query": "beacon", "scope": "all"}),
            "server.timeouts.search",
        ),
        ("edges", single, "server.timeouts.edges"),
        (
            "edges",
            package_edges_request(&[symbol, other])?,
            "server.timeouts.edges",
        ),
    ] {
        // Each read reaches the endpoint. A client that has already timed out remembers
        // that failure for `global.failure_ttl` and answers the next request at once.
        let workspace = served_dependent_workspace(Some(&configuration)).await?;
        let (directory, client, server_task) = workspace.served;
        let sent = fixture.requests().await.len();
        let started = tokio::time::Instant::now();
        let failure = failed_call(client.call_tool(tool_request(tool, &args)).await)?;
        assert!(started.elapsed() < READ_DELAY, "one deadline bounds {tool}");
        assert_eq!(
            failure.code,
            ErrorCode::TemporarilyUnavailable,
            "{}",
            failure.text
        );
        assert!(failure.text.contains(UNFINISHED), "{}", failure.text);
        assert!(failure.text.contains(key), "{}", failure.text);
        assert!(fixture.requests().await.len() > sent);
        drop(directory);
        client.cancel().await?;
        server_task.await?;
    }
    Ok(())
}

/// A silent global API costs one read its deadline; the next read fails without asking it.
#[tokio::test]
async fn a_held_global_answer_is_waited_for_once() -> TestResult {
    let hold = Duration::from_mins(1);
    let symbol = global_api::collected_identity(SymbolFixture::Valid, "beacon");
    let search = json!({"query": "beacon", "target": "symbol", "scope": "all"});
    let edges = package_edges_request(std::slice::from_ref(&symbol))?;
    let mut cases = Vec::new();
    for (hold, tool, arguments) in [
        (Hold::Capabilities(hold), "search_retrieval", &search),
        (Hold::Read(hold), "search_retrieval", &search),
        (Hold::Read(hold), "edges", &edges),
    ] {
        let fixture = GlobalFixture::start_holding(SymbolFixture::Valid, Some(hold)).await?;
        let configuration = format!(
            "[server]\ntimeouts.search = \"4s\"\ntimeouts.edges = \"4s\"\n\n\
             [global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
             timeouts.request = \"30s\"\ntimeouts.connect = \"100ms\"\nfailure_ttl = \"1h\"\n\n\
             {DEMO_PACKAGE}",
            fixture.endpoint
        );
        let workspace = served_dependent_workspace(Some(&configuration)).await?;
        cases.push((fixture, workspace, tool, arguments));
    }
    // Each case has a server and a global API of its own, so all of them wait at the same time.
    let waits = cases
        .into_iter()
        .map(|(fixture, workspace, tool, arguments)| {
            Box::pin(async move {
                // The directory of the path dependency stays until the case ends.
                let DependentWorkspace { _helper, served } = workspace;
                let (directory, client, server_task) = served;
                failed_call(client.call_tool(tool_request(tool, arguments)).await)?;
                let sent = fixture.requests().await.len();
                assert!(sent >= 1, "{tool} asks the global API");
                let later = failed_call(client.call_tool(tool_request(tool, arguments)).await)?;
                assert_eq!(
                    later.code,
                    ErrorCode::TemporarilyUnavailable,
                    "{}",
                    later.text
                );
                assert!(later.text.contains("deadline"), "{}", later.text);
                assert_eq!(fixture.requests().await.len(), sent, "{tool}");
                drop(directory);
                client.cancel().await?;
                server_task.await?;
                TestResult::<()>::Ok(())
            })
        });
    futures_util::future::try_join_all(waits).await?;
    Ok(())
}

/// A graph query whose global request stays unanswered costs one deadline: the next one fails
/// without asking. The exact symbol, its syntax and a nested search each ask on their own.
#[tokio::test]
async fn a_graph_query_waits_for_a_held_global_answer_once() -> TestResult {
    let hold = Duration::from_mins(1);
    let owner = global_api::collected_identity(SymbolFixture::Valid, "beacon");
    let public = workspace_client::symbol_request(&owner)?;
    let symbol = public["symbol"].as_str().ok_or("public address")?;
    let exact = json!({
        "query": format!("SELECT ?kind {{ ?element a :SyntaxElement; :of <{symbol}>; :kind ?kind }}"),
        "context": package_context(),
    });
    let search = json!({"query":
        "SELECT ?symbol { SERVICE :search { ?hit :query 'beacon'; :scope 'global'; :target 'symbol'; :symbol ?symbol } }"
    });
    let mut cases = Vec::new();
    for (hold, arguments, held) in [
        (Hold::LaterSymbols(hold), &exact, "/symbols"),
        (Hold::Sources(hold), &exact, "/sources"),
        (Hold::Read(hold), &search, "/search"),
    ] {
        let fixture = GlobalFixture::start_holding(SymbolFixture::Valid, Some(hold)).await?;
        let configuration = format!(
            "[server]\ntimeouts.search = \"4s\"\n\n\
             [global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
             timeouts.request = \"30s\"\ntimeouts.connect = \"100ms\"\nfailure_ttl = \"1h\"\n\n\
             {DEMO_PACKAGE}",
            fixture.endpoint
        );
        let served = served_probe_workspace(configuration).await?;
        cases.push((fixture, served, arguments, held));
    }
    // Each case has a server and a global API of its own, so all of them wait at the same time.
    let waits = cases.into_iter().map(|(fixture, served, arguments, held)| {
        Box::pin(async move {
            let (directory, client, server_task) = served;
            failed_call(client.call_tool(tool_request("search", arguments)).await)?;
            let sent = fixture.requests().await;
            let last = sent.last().ok_or("the query asks the global API")?;
            assert!(last.path().ends_with(held), "{held}: {sent:?}");
            let later = failed_call(client.call_tool(tool_request("search", arguments)).await)?;
            assert_eq!(
                later.code,
                ErrorCode::TemporarilyUnavailable,
                "{}",
                later.text
            );
            assert!(later.text.contains("deadline"), "{}", later.text);
            assert_eq!(fixture.requests().await.len(), sent.len(), "{held}");
            drop(directory);
            client.cancel().await?;
            server_task.await?;
            TestResult::<()>::Ok(())
        })
    });
    futures_util::future::try_join_all(waits).await?;
    Ok(())
}

/// How long the fixture holds the global answer an outgoing walk waits for: past the
/// request deadline [`CALLEE_WALK_BUDGET`] sets, however slow the machine running the test.
const CALLEE_HOLD: Duration = Duration::from_secs(60);

/// The `server.timeouts.search` an outgoing walk against a held global answer runs
/// under: the scripted engine's walk fits in the nine tenths of it the walk may spend,
/// and the held answer outlasts all of it.
const CALLEE_WALK_BUDGET: &str = "5s";

/// A module whose `counted` calls the standard library's `len`, the callee an outgoing
/// walk asks the global API to name.
const CALLEE_FILES: &[(&str, &str)] = &[
    (
        "pyproject.toml",
        "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['app']\n",
    ),
    ("app.py", "def counted() -> int:\n    return len([1])\n"),
];

/// Confirms the local engine answers callers before a deadline test waits on the global API.
async fn await_local_caller(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    fixture: &GlobalFixture,
) -> TestResult {
    let incoming = json!({
        "traversal": { "seed": "rift://symbol/rust/walk#beacon", "direction": "in" }
    });
    let (answer, logged_warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        client,
        tool_request("search_retrieval", &incoming),
    ))
    .await?;
    let results = answer["results"]
        .as_array()
        .ok_or("the local caller walk returns results")?;
    assert_eq!(results.len(), 2, "{answer:#}");
    for (hit, (from, kind)) in results.iter().zip([
        ("rift://symbol/rust/walk", "contains"),
        ("rift://symbol/rust/walk#caller", "references"),
    ]) {
        assert_eq!(hit["hit"]["symbol"]["fqdn"], from, "{answer:#}");
        let path = hit["traversal_path"].as_array().ok_or("incoming path")?;
        assert_eq!(path.len(), 1);
        assert_eq!(path[0]["direction"], "in");
        let edge = &path[0]["edge"];
        assert_eq!(edge["from"], from);
        assert_eq!(edge["to"], "rift://symbol/rust/walk#beacon");
        assert_eq!(edge["kinds"], json!([kind]));
    }
    assert!(
        logged_warnings.iter().all(|warning| !warning["code"]
            .as_str()
            .is_some_and(|code| code.starts_with("engine_"))),
        "the local engine answers without warnings: {logged_warnings:#?}"
    );
    assert!(
        fixture.requests().await.is_empty(),
        "the local caller walk makes no global request"
    );
    Ok(())
}

/// An outgoing walk from `caller` against a fixture holding `hold` past the request
/// deadline: the walk answers well before the held answer would have arrived, the
/// standard library callee drops, and the read logs the timeout warning.
async fn outgoing_walk_past_a_held_global_answer(hold: Hold) -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        hold: Some(hold),
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[server]\ntimeouts.search = \"{CALLEE_WALK_BUDGET}\"\n\n\
         [global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"30s\"\ntimeouts.connect = \"100ms\"\n",
        fixture.endpoint
    );
    let runtime = matches!(hold, Hold::Declarations(_));
    let (callee_uri, callee_line) = if runtime {
        runtime_callee_position()?
    } else {
        ("${uri%/lib.rs}/node_modules/demo/index.js".to_owned(), 0)
    };
    let source_uri =
        "\\\"uri\\\":\\\"$uri\\\",\\\"range\\\":{\\\"start\\\":{\\\"line\\\":CALLEE_LINE";
    let scripted_uri = format!(
        "\\\"uri\\\":\\\"{callee_uri}\\\",\\\"range\\\":{{\\\"start\\\":{{\\\"line\\\":CALLEE_LINE"
    );
    let script = fake_engine::SCRIPTED_CALLS_ENGINE
        .replace(source_uri, &scripted_uri)
        .replace("PROGRESS", announced_work::ANNOUNCED_WORK)
        .replace("CALLEE_LINE", &callee_line.to_string())
        .replace("CALLER_LINE", "3");
    let (_engine, engine_configuration) = fake_engine::rust_engine(&script)?;
    let configuration = format!("{configuration}\n{engine_configuration}");
    let mut files = vec![
        (
            "Cargo.toml",
            "[package]\nname = \"walk\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n",
        ),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.98\"\n"),
        (
            "lib.rs",
            "pub fn beacon() {}\n\npub fn caller() {\n    std::cmp::max(1, 2);\n}\n",
        ),
    ];
    if !runtime {
        files.extend([
            ("package.json", r#"{"name":"walk","dependencies":{"demo":"1.0.0"}}"#),
            (".npmrc", "registry=https://registry.npmjs.org/\n"),
            ("package-lock.json", r#"{"packages":{"node_modules/demo":{"version":"1.0.0","resolved":"https://registry.npmjs.org/demo/-/demo-1.0.0.tgz"}}}"#),
            ("node_modules/demo/package.json", r#"{"name":"demo","version":"1.0.0"}"#),
            ("node_modules/demo/index.js", "function beacon() {}\n"),
        ]);
    }
    let (_directory, client, server_task) =
        workspace_client::served_prepared_workspace(&files, Some(configuration), |root| {
            if runtime {
                enable_runtime_resolution(root);
            }
        })
        .await?;
    await_local_caller(&client, &fixture).await?;
    let walk = json!({
        "traversal": { "seed": "rift://symbol/rust/walk#caller", "direction": "out" }
    });
    let started = tokio::time::Instant::now();
    let (answer, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &walk),
    ))
    .await?;
    let elapsed = started.elapsed();
    assert!(
        elapsed < CALLEE_HOLD,
        "the request deadline must end the wait: elapsed={elapsed:?}"
    );
    assert_eq!(warnings[0]["code"], "callees_dropped", "{answer:#}");
    assert_eq!(warnings[0]["callees"], 1, "{answer:#}");
    assert_eq!(
        warnings[1],
        json!({"code": "global_api_unavailable", "failure_class": "timeout"}),
        "{answer:#}"
    );
    let held_route = if runtime { "/sources" } else { "/stats" };
    let requests = fixture.requests().await;
    assert!(
        requests
            .iter()
            .any(|request| request.uri.ends_with(held_route)),
        "the deadline ends an actual held {held_route} request: answer={answer:#}; requests={requests:#?}"
    );
    rift_tracing::info!(stage = "client.cancel", "stop stage started");
    client.cancel().await?;
    rift_tracing::info!(stage = "client.cancel", "stop stage ended");
    rift_tracing::info!(stage = "server_task", "stop stage started");
    server_task.await?;
    rift_tracing::info!(stage = "server_task", "stop stage ended");
    rift_tracing::info!(stage = "return", "stop stage ended");
    Ok(())
}

fn enable_runtime_resolution(root: &std::path::Path) {
    let path = root.join("rift.toml");
    let text = fs::read_to_string(&path).expect("the fixture configuration reads");
    fs::write(
        path,
        text.replace("resolution = \"static\"", "resolution = \"auto\""),
    )
    .expect("the fixture enables the existing runtime resolver");
}

fn runtime_callee_position() -> Result<(String, usize), Box<dyn std::error::Error>> {
    let sysroot = std::process::Command::new("rustup")
        .args(["run", "1.98", "rustc", "--print", "sysroot"])
        .output()?;
    assert!(
        sysroot.status.success(),
        "the installed runtime names its sysroot"
    );
    let source = std::path::PathBuf::from(String::from_utf8(sysroot.stdout)?.trim())
        .join("lib/rustlib/src/rust/library/core/src/cmp.rs");
    let text = fs::read_to_string(&source)?;
    let line = text
        .lines()
        .position(|line| line.starts_with("pub ") && line.contains("fn max<"))
        .ok_or("the installed runtime source declares max")?;
    Ok((
        reqwest::Url::from_file_path(&source)
            .map_err(|()| "the installed runtime source has an absolute path")?
            .to_string(),
        line,
    ))
}

/// Capability discovery held past the request deadline names no callee.
#[tokio::test]
async fn request_deadline_bounds_the_capabilities_an_outgoing_walk_waits_for() -> TestResult {
    outgoing_walk_past_a_held_global_answer(Hold::Capabilities(CALLEE_HOLD)).await
}

/// A declarations answer held past the request deadline names no callee.
#[tokio::test]
async fn request_deadline_bounds_the_declarations_an_outgoing_walk_waits_for() -> TestResult {
    outgoing_walk_past_a_held_global_answer(Hold::Declarations(CALLEE_HOLD)).await
}

/// A Python version pin does not establish an installed runtime owner for bundled stubs.
#[tokio::test]
async fn unversioned_python_runtime_positions_remain_unasked() -> TestResult {
    let fixture =
        GlobalFixture::start_holding(SymbolFixture::Valid, Some(Hold::Declarations(CALLEE_HOLD)))
            .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n\
         [languages.python.lsp]\nembedded = \"ty\"\n",
        fixture.endpoint
    );
    let mut files = CALLEE_FILES.to_vec();
    files.push((".python-version", "3.12.3\n"));
    let (_directory, client, server_task) = served_workspace(&files, Some(configuration)).await?;
    let walk = json!({
        "traversal": {"seed": "rift://symbol/python/app#counted", "direction": "out"}
    });
    let (answer, logged_warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &walk),
    ))
    .await?;
    assert_eq!(logged_warnings[0]["code"], "callees_dropped", "{answer:#}");
    assert_eq!(logged_warnings[0]["callees"], 1, "{answer:#}");
    assert!(
        logged_warnings.len() == 1,
        "an unproved runtime owner does not become a global service failure: {answer:#}"
    );
    assert!(
        fixture.requests().await.is_empty(),
        "unversioned positions are unasked"
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// The Python files of a project whose engine finds what they use of the installed package
/// `greeting`.
struct EngineProject<'text> {
    app: &'text str,
    /// The text of `greeting/__init__.py`.
    package: &'text str,
    /// The file of the package that declares what the app uses: its path and text.
    declaring: (&'text str, &'text str),
}

/// An app that reaches `greet` through a name only the language engine follows.
const FOLLOWED_CALL: EngineProject<'_> = EngineProject {
    app: "from greeting import core\n\n\ndef hello():\n    module = core\n    module.greet('a')\n",
    package: "",
    declaring: ("greeting/core.py", global_api::GREETING_SOURCE),
};

/// Serves `project` with the `[global]` table `global`, once its symbols are published.
async fn served_engine_project(
    project: &EngineProject<'_>,
    global: &str,
) -> TestResult<ServedWorkspace> {
    let configuration = format!(
        "[source]\nexclude = ['.venv/**']\n[languages.python.lsp]\nembedded = 'ty'\n{global}"
    );
    let (declaring_path, declaring_text) = project.declaring;
    let record =
        format!("greeting/__init__.py,,\n{declaring_path},,\ngreeting-1.0.0.dist-info/RECORD,,\n");
    let site = if cfg!(windows) {
        ".venv/Lib/site-packages"
    } else {
        ".venv/lib/python3.12/site-packages"
    };
    let [package, declaring, record_path] = [
        "greeting/__init__.py",
        declaring_path,
        "greeting-1.0.0.dist-info/RECORD",
    ]
    .map(|file| format!("{site}/{file}"));
    let files = [
        (
            "pyproject.toml",
            "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['greeting>=1']\n",
        ),
        (
            "uv.lock",
            "version = 1\n[[package]]\nname = 'app'\nversion = '0.1.0'\nsource = {editable = '.'}\n\
             [[package]]\nname = 'greeting'\nversion = '1.0.0'\nsource = {registry = 'https://pypi.org/simple'}\n",
        ),
        (
            ".venv/pyvenv.cfg",
            "home = /usr/bin\nversion_info = 3.12.4\n",
        ),
        (package.as_str(), project.package),
        (declaring.as_str(), declaring_text),
        (record_path.as_str(), record.as_str()),
        ("app.py", project.app),
    ];
    let served = served_workspace(&files, Some(configuration)).await?;
    workspace_client::captured_seed(&served.1, "hello", "app.py").await?;
    Ok(served)
}

/// The `[global]` table of the service at `endpoint`, whose requests do not end on their own
/// while a test runs.
fn patient_global(endpoint: &str) -> String {
    format!("[global]\nenabled = true\nendpoint = \"{endpoint}\"\ntimeouts.request = \"60s\"\n")
}

/// The outgoing `edges` of the functions `names` of `app.py`, with the tools that found each.
async fn engine_edges(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    names: &[&str],
) -> TestResult<Value> {
    let addresses = names
        .iter()
        .map(|name| format!("rift://symbol/python/app#{name}"))
        .collect::<Vec<_>>();
    let request = json!({
        "symbol": addresses,
        "direction": "out",
        "include": ["providers"],
    });
    call_retrying_acceptance(client, tool_request("edges", &request)).await
}

/// Requires the outgoing edges of symbol `index` in `answer` to hold one to `target` that the
/// engine found.
fn assert_engine_edge(answer: &Value, index: usize, target: &str) -> TestResult {
    let rows = answer["symbols"][index]["edges"]["out"]["items"]
        .as_array()
        .ok_or("outgoing edges")?;
    assert!(
        rows.iter().any(|row| {
            row["symbol"] == target
                && row["providers"]
                    .as_array()
                    .is_some_and(|providers| providers.contains(&json!("engine")))
        }),
        "{target}: {answer:#}"
    );
    Ok(())
}

const GREET: &str = "rift://symbol/python/greeting/core#greet";

#[tokio::test]
async fn an_installed_target_keeps_the_outgoing_edges_of_its_release() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        edges: EdgeFixture::InstalledPython,
        ..FixtureOptions::default()
    })
    .await?;
    let global = patient_global(&fixture.endpoint);
    let (_directory, client, server_task) = served_engine_project(&FOLLOWED_CALL, &global).await?;
    assert_engine_edge(&engine_edges(&client, &["hello"]).await?, 0, GREET)?;
    let request = json!({
        "symbol": GREET,
        "source": global_api::named_source(&global_api::NAMED_POSITIONS[1]),
        "direction": "out",
    });
    let answer = call_retrying_acceptance(&client, tool_request("edges", &request)).await?;
    let rows = answer["symbols"][0]["edges"]["out"]["items"]
        .as_array()
        .ok_or("outgoing edges")?;
    let target = global_api::named_identity(&global_api::NAMED_POSITIONS[2]);
    assert!(
        rows.iter()
            .any(|row| row["symbol"] == target && row["kind"] == "references"),
        "{answer:#}"
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Installed sources name what the engine found while the global API does not answer: the
/// read does not wait for it until its deadline.
#[tokio::test]
async fn an_engine_target_comes_from_installed_sources_beside_a_silent_global_api() -> TestResult {
    let fixture =
        GlobalFixture::start_holding(SymbolFixture::Valid, Some(Hold::UntilRelease)).await?;
    let global = patient_global(&fixture.endpoint);
    let (_directory, client, server_task) = served_engine_project(&FOLLOWED_CALL, &global).await?;
    let started = tokio::time::Instant::now();
    assert_engine_edge(&engine_edges(&client, &["hello"]).await?, 0, GREET)?;
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// The reads of one answer share one wait for a silent global API: after it no engine target
/// asks again. The names the project writes are asked for once beside it.
#[tokio::test]
async fn the_engine_targets_of_many_symbols_wait_for_a_silent_global_api_once() -> TestResult {
    let names = ["hello", "two", "three", "four", "five", "six", "seven"];
    let functions = names.map(|name| {
        format!("\n\ndef {name}(greeting: core.Greeting) -> core.Greeting:\n    return greeting\n")
    });
    let project = EngineProject {
        app: &format!("from greeting import core\n{}", functions.concat()),
        declaring: ("greeting/core.py", global_api::GREETING_MODEL_SOURCE),
        ..FOLLOWED_CALL
    };
    let fixture =
        GlobalFixture::start_holding(SymbolFixture::Valid, Some(Hold::UntilRelease)).await?;
    let global = patient_global(&fixture.endpoint);
    let (_directory, client, server_task) = served_engine_project(&project, &global).await?;
    let answer = engine_edges(&client, &names).await?;
    for index in 0..names.len() {
        assert_engine_edge(
            &answer,
            index,
            "rift://symbol/python/greeting/core#Greeting",
        )?;
    }
    let asked = fixture.requests().await.len();
    assert!(asked <= 2, "{asked} requests: {answer:#}");
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A target that installed sources do not name waits for the global API, so its edge is not
/// missing because the answer came late. The end of the brief wait before it says nothing about
/// the service, also when that wait is longer than `global.timeouts.connect`.
#[tokio::test]
async fn an_engine_target_that_is_not_installed_waits_for_the_global_api() -> TestResult {
    let fixture =
        GlobalFixture::start_holding(SymbolFixture::Valid, Some(Hold::UntilRelease)).await?;
    // RECORD admits the whole import folder. The engine can read this declaration,
    // but its file lies beyond the size the installed source reader accepts.
    let source = format!("{}# {}\n", global_api::GREETING_SOURCE, "x".repeat(1024));
    let project = EngineProject {
        declaring: ("greeting/core.py", &source),
        ..FOLLOWED_CALL
    };
    let global = format!(
        "{}timeouts.connect = \"150ms\"\n[providers.syntax]\nmax_file = \"1kb\"\n",
        patient_global(&fixture.endpoint)
    );
    let (_directory, client, server_task) = served_engine_project(&project, &global).await?;
    let release = async {
        // The second request shows that the brief wait for the first one ended.
        for _attempt in 0..1_000 {
            if fixture.requests().await.len() >= 2 {
                fixture.release();
                return TestResult::<()>::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err("the read asked the global API once only".into())
    };
    let read = engine_edges(&client, &["hello"]);
    let (answer, ()) = futures_util::future::try_join(read, release).await?;
    assert_engine_edge(&answer, 0, GREET)?;
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// The project writes `greeting#Greeting` and the engine finds `greeting/model#Greeting`. One
/// `has_type` row stands for both, and the rows are the same whatever the global API does.
#[tokio::test]
async fn a_target_that_analysis_and_the_engine_found_is_one_row_in_every_state() -> TestResult {
    let project = EngineProject {
        app: "from greeting import Greeting\n\n\ndef hello(greeting: Greeting) -> Greeting:\n    return greeting\n",
        package: "from greeting.model import Greeting\n",
        declaring: ("greeting/model.py", global_api::GREETING_MODEL_SOURCE),
    };
    let slow = Hold::Capabilities(Duration::from_secs(3));
    let mut listed = Vec::new();
    for (state, hold) in [
        ("off", None),
        ("answered", None),
        ("slow", Some(slow)),
        ("silent", Some(Hold::UntilRelease)),
    ] {
        let fixture = GlobalFixture::start_holding(SymbolFixture::Valid, hold).await?;
        let global = if state == "off" {
            "[global]\nenabled = false\n".to_owned()
        } else {
            patient_global(&fixture.endpoint)
        };
        let (_directory, client, server_task) = served_engine_project(&project, &global).await?;
        let answer = engine_edges(&client, &["hello"]).await?;
        let out = &answer["symbols"][0]["edges"]["out"];
        let rows = out["items"]
            .as_array()
            .ok_or("outgoing edges")?
            .iter()
            .map(|row| {
                let places = row["at"].as_array().map(Vec::len);
                json!([row["kind"], row["symbol"], places, row["providers"]])
            })
            .collect::<Vec<_>>();
        assert_eq!(out["total"], rows.len(), "{state}: {answer:#}");
        let types = rows
            .iter()
            .filter(|row| row[0] == "has_type")
            .collect::<Vec<_>>();
        let [greeting] = types.as_slice() else {
            return Err(format!("{state}: one row names the type: {answer:#}").into());
        };
        assert_eq!(
            greeting[1], "rift://symbol/python/greeting/model#Greeting",
            "{state}: {answer:#}"
        );
        assert_eq!(
            greeting[3],
            json!(["engine", "static"]),
            "{state}: {answer:#}"
        );
        listed.push((state, rows));
        client.cancel().await?;
        server_task.await?;
    }
    let (_, expected) = listed.remove(0);
    for (state, rows) in listed {
        assert_eq!(rows, expected, "{state}");
    }
    Ok(())
}

/// A path dependency outside the workspace reaches no index: the package hits come from
/// the global index alone, and the answer names the path entry with the capability Rift
/// does not have yet, the exact package the collection lacks, and the package requirement
/// it cannot resolve.
#[tokio::test]
async fn remote_reads_report_locally_unserved_entries() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{THREE_PACKAGES}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    let (answer, logged_warnings) = ReadDiagnostics::observe(search_symbols(
        &client,
        json!({"target":"symbol", "query":"\"helper_beacon\"","scope":"all"}),
    ))
    .await?;
    let hits = answer["results"].as_array().ok_or("hits are an array")?;
    assert_eq!(
        hits.iter()
            .map(|hit| hit["unit"].clone())
            .collect::<Vec<_>>(),
        [json!(COLLECTED_UNIT)],
        "the helper outside the workspace is analyzed nowhere: {answer:#}"
    );
    let (warnings, _page_warnings): (Vec<&Value>, Vec<&Value>) = logged_warnings
        .iter()
        .partition(|warning| warning["code"] != "global_page_warning");
    let codes: Vec<&str> = warnings
        .iter()
        .filter_map(|warning| warning["code"].as_str())
        .collect();
    assert_eq!(codes, ["package_unavailable"], "{answer:#}");
    assert_eq!(
        *warnings[0],
        json!({
            "code": "package_unavailable",
            "entry": {
                "manager": "cargo",
                "name": "helper",
                "version": "0.1.0",
                "availability": "path"
            },
            "reason": "Currently rift doesn't support indexing dependencies by path. If you're \
                       interested in this capability, please upvote it at \
                       https://github.com/volarized/rift/issues/392."
        })
    );
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn successful_search_uses_remote_phases_without_local_request_fields() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{THREE_PACKAGES}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    let answer = call_tool(
        &client,
        "search",
        json!({"query":"helper_beacon demo","scope":"global"}),
    )
    .await?;
    assert!(
        answer["results"]
            .as_array()
            .is_some_and(|results| { results.iter().any(|hit| hit["unit"] == COLLECTED_UNIT) }),
        "{answer:#}"
    );

    let requests = fixture.requests().await;
    let selection = requests
        .iter()
        .filter_map(|request| request.body.as_ref())
        .find_map(|body| body.get("context"))
        .ok_or("read context is recorded")?;
    let packages = selection["packages"]
        .as_array()
        .ok_or("package selections")?;
    for name in ["demo", "absent", "wanted"] {
        assert!(
            packages.iter().any(|entry| entry["name"] == name),
            "{selection:#}"
        );
    }

    let searches = requests
        .iter()
        .filter(|request| {
            request.uri.contains("/v1/search?")
                && request
                    .body
                    .as_ref()
                    .is_none_or(|body| body.get("pattern").is_none())
        })
        .collect::<Vec<_>>();
    assert_eq!(searches.len(), 2, "{requests:#?}");
    assert_eq!(
        searches[0].body.as_ref().map(|body| &body["phase"]),
        Some(&json!("precise"))
    );
    assert_eq!(
        searches[1].body.as_ref().map(|body| &body["phase"]),
        Some(&json!("broad"))
    );
    for request in searches {
        let body = request.body.as_ref().ok_or("search body is recorded")?;
        assert_eq!(&body["context"], selection);
        let rendered = body.to_string();
        assert!(!rendered.contains("src/lib.rs"));
        assert!(!rendered.contains("local_beacon"));
        assert!(!rendered.contains("RIFT_TEST_GLOBAL_TOKEN"));
    }
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Released history is refused as a whole without acquiring candidate metadata.
#[tokio::test]
async fn a_package_history_query_names_what_is_not_served() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (_directory, client, server_task) = workspace.served;
    for id in [
        global_api::collected_identity(SymbolFixture::Valid, "beacon"),
        global_api::named_identity(&global_api::NAMED_POSITIONS[0]),
    ] {
        for predicate in ["introducedIn", "changedIn", "removedIn"] {
            let text = format!("SELECT ?release {{ <{id}> :{predicate} ?release }}");
            let request = tool_request(
                "search",
                &json!({"query": text, "context":package_context()}),
            );
            let failure = failed_call(client.call_tool(request).await)?;
            assert_eq!(
                failure.code,
                ErrorCode::CapabilityUnavailable,
                "{failure:?}"
            );
            assert!(
                failure
                    .message
                    .contains("history of released packages and runtimes"),
                "{failure:?}"
            );
        }
    }
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Ordinary prose keeps the broad full-text order before the requested result limit.
#[tokio::test]
async fn test_global_prose_search_preserves_broad_full_text_order() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    for limit in [1_usize, 2] {
        let request = json!({
            "query": global_api::BROAD_BODY_MATCH_QUERY,
            "scope": "global",
            "max_results": limit,
            "include": {"source": true, "score": true}
        });
        let answer = call_tool(&client, "search", request).await?;
        let results = answer["results"]
            .as_array()
            .ok_or("search carries results")?;
        assert_eq!(results.len(), limit, "{answer:#}");
        for (hit, name) in results.iter().zip(["helper_beacon", "beacon"]) {
            assert_eq!(hit["hit"]["symbol"]["name"], name, "{answer:#}");
            let identity = global_api::collected_identity(SymbolFixture::Valid, name);
            assert_eq!(hit["hit"]["symbol"]["fqdn"], identity, "{answer:#}");
            assert_eq!(hit["source"], format!("pub fn {name}() {{}}"), "{answer:#}");
            assert!(hit["score"].is_number(), "{answer:#}");
        }
    }
    let requests = search_requests(&fixture).await;
    assert_eq!(requests.len(), 4, "{requests:#?}");
    for (request, phase) in requests
        .iter()
        .zip(["precise", "broad", "precise", "broad"])
    {
        let body = request.body.as_ref().ok_or("search body is recorded")?;
        assert_eq!(body["identifiers"], json!([]));
        assert_eq!(body["phase"], phase);
        assert_eq!(body["query"], global_api::BROAD_BODY_MATCH_QUERY);
    }
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// The search requests `fixture` received, in order.
async fn search_requests(fixture: &GlobalFixture) -> Vec<global_api::ObservedRequest> {
    fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| {
            request.uri.contains("/v1/search?")
                && request
                    .body
                    .as_ref()
                    .is_none_or(|body| body.get("pattern").is_none())
        })
        .collect()
}

/// A search asks each phase for one page at the smaller of the client's bound and the
/// advertised `page_limit_max`: 200 against a service advertising 200, 1,000 against one
/// advertising 1,000, and one request per phase either way.
#[tokio::test]
async fn a_search_asks_one_page_per_phase_at_the_advertised_limit() -> TestResult {
    for (advertised, limit) in [
        (200, "page=1&max_results=200"),
        (1_000, "page=1&max_results=1000"),
    ] {
        let fixture = GlobalFixture::start_with(FixtureOptions {
            page_limit_max: advertised,
            ..FixtureOptions::default()
        })
        .await?;
        let configuration = format!(
            "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
             timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
            fixture.endpoint
        );
        let workspace = served_dependent_workspace(Some(&configuration)).await?;
        let (directory, client, server_task) = workspace.served;
        let answer = call_tool(
            &client,
            "search",
            json!({"query":"helper_beacon demo","scope":"global"}),
        )
        .await?;
        assert!(
            answer["results"]
                .as_array()
                .is_some_and(|results| results.iter().any(|hit| hit["unit"] == COLLECTED_UNIT)),
            "{answer:#}"
        );
        let searches = search_requests(&fixture).await;
        assert_eq!(searches.len(), 2, "{searches:#?}");
        for request in &searches {
            assert!(
                request.uri.ends_with(limit),
                "{advertised}: {}",
                request.uri
            );
        }
        drop(directory);
        client.cancel().await?;
        server_task.await?;
    }
    Ok(())
}

/// A search page carries a publication change warning with the
/// page's `publication_changed` as a `global_page_warning`:
/// search stays at one request per phase.
#[tokio::test]
async fn a_page_warning_preserves_the_answer() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        publication_changed: true,
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    let (answer, logged_warnings) = ReadDiagnostics::observe(call_tool(
        &client,
        "search",
        json!({"query":"helper_beacon demo","scope":"global","include":{"source": true}}),
    ))
    .await?;
    assert!(
        answer["results"]
            .as_array()
            .is_some_and(|results| results.iter().any(|hit| hit["unit"] == COLLECTED_UNIT)),
        "{answer:#}"
    );
    let truncated: Vec<&Value> = logged_warnings
        .iter()
        .filter(|warning| {
            warning["code"] == "global_page_warning"
                && warning["warning_code"] == "publication_changed"
        })
        .collect();
    assert_eq!(
        truncated,
        [&json!({
            "code": "global_page_warning",
            "warning_code": "publication_changed",
            "detail": "the publication changed during the read"
        })],
        "{answer:#}"
    );
    let searches = search_requests(&fixture).await;
    assert_eq!(searches.len(), 2, "{searches:#?}");
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// The pattern requests `fixture` received, in order.
async fn pattern_requests(fixture: &GlobalFixture) -> Vec<global_api::ObservedRequest> {
    fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| {
            request.uri.contains("/v1/search?")
                && request
                    .body
                    .as_ref()
                    .is_some_and(|body| body.get("pattern").is_some())
        })
        .collect()
}

/// What a `global` search for `fn helper_\w+` with `target: "all"` and `source` answers: the
/// collected declaration holding the match, then the match itself, both addressed by `unit`.
fn helper_beacon_pattern_hits() -> Value {
    json!([
        {
            "hit": {
                "target": "symbol",
                "symbol": {
                    "fqdn": global_api::collected_identity(SymbolFixture::Valid, "helper_beacon"),
                    "registry": "crates.io",
                    "language": "rust",
                    "name": "helper_beacon",
                    "kind": "function",
                    "origin": {
                        "location": "dependency",
                        "package": {"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"},
                        "source_kind": "authored"
                    }
                }
            },
            "matched_by": ["content"],
            "source": "pub fn helper_beacon() {}",
            "range": {"start": 0, "end": 25},
            "line": 1,
            "unit": COLLECTED_UNIT
        },
        {
            "hit": {"target": "file", "size": 45},
            "matched_by": ["content"],
            "source": "pub fn helper_beacon() {}",
            "range": {"start": 4, "end": 20},
            "line": 1,
            "unit": COLLECTED_UNIT
        }
    ])
}

#[tokio::test]
async fn pattern_project_path_skips_packages() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        page_limit_max: 1,
        pattern_total: Some(200_000),
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    let answer = call_retrying_acceptance(
        &client,
        tool_request(
            "search",
            &json!({"query": "SELECT ?line { SERVICE :search {
            ?hit :pattern 'beacon'; :target 'file'; :scope 'all'; :path 'src/lib.rs'; :line ?line
        } }"}),
        ),
    )
    .await?;
    assert_eq!(
        answer["answer"]["bindings"].as_array().map(Vec::len),
        Some(2),
        "{answer:#}"
    );
    assert!(pattern_requests(&fixture).await.is_empty());
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn project_and_package_matches_refuse_before_the_second_page() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        page_limit_max: 1,
        pattern_total: Some(199_999),
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    let failure = failed_call(
        client.call_tool(tool_request(
            "search_retrieval",
            &json!({"pattern": r"fn \w*beacon", "scope": "all", "target": "all", "max_results": 1}),
        )).await,
    )?;
    assert_eq!(failure.code, ErrorCode::InvalidRequest, "{}", failure.text);
    assert!(failure.text.contains("200001"), "{}", failure.text);
    assert_eq!(pattern_requests(&fixture).await.len(), 1);
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A package pattern spanning producer pages keeps every match and pins the revision.
#[tokio::test]
async fn package_pattern_reads_every_published_page() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        page_limit_max: 1,
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    let answer = call_tool(
        &client,
        "search",
        json!({
            "pattern": r"fn \w*beacon", "scope":"global", "target":"file"
        }),
    )
    .await?;
    assert_eq!(
        answer["results"].as_array().map(Vec::len),
        Some(2),
        "{answer:#}"
    );
    let requests = pattern_requests(&fixture).await;
    assert_eq!(requests.len(), 2, "{requests:#?}");
    assert_eq!(
        requests[1]
            .body
            .as_ref()
            .and_then(|body| body.get("revision")),
        Some(&json!("corpus-v1"))
    );
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A `pattern` whose `scope` reaches packages answers the package matches from one page of
/// the global API's pattern search: `global` alone, `all` after the project's own. A package
/// match answers a file hit addressed by `unit` and a symbol hit for the declaration holding
/// it, each with its source when the request includes it.
#[tokio::test]
async fn a_package_scoped_pattern_answers_package_matches_from_one_request() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;

    let global = call_tool(
        &client,
        "search",
        json!({
            "pattern": r"fn helper_\w+",
            "scope": "global",
            "target": "all",
            "include": {"source": true}
        }),
    )
    .await?;
    assert_eq!(
        global["results"],
        helper_beacon_pattern_hits(),
        "{global:#}"
    );

    let all = call_tool(
        &client,
        "search",
        json!({"pattern": r"fn \w*beacon", "scope": "all", "target": "file"}),
    )
    .await?;
    let addressed: Vec<(&Value, &Value)> = all["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|hit| (&hit["path"], &hit["unit"]))
        .collect();
    let project = json!("src/lib.rs");
    let package = json!(COLLECTED_UNIT);
    assert_eq!(
        addressed,
        [
            (&project, &Value::Null),
            (&project, &Value::Null),
            (&Value::Null, &package),
            (&Value::Null, &package),
        ],
        "the project's matches first, then the package's: {all:#}"
    );

    let local = call_tool(&client, "search", json!({"pattern": r"fn \w*beacon"})).await?;
    assert!(
        local["results"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|hit| hit["path"] == project),
        "{local:#}"
    );

    let requests = pattern_requests(&fixture).await;
    assert_eq!(
        requests.len(),
        2,
        "one request per package-scoped search: {requests:#?}"
    );
    let bodies: Vec<&Value> = requests
        .iter()
        .filter_map(|request| request.body.as_ref())
        .collect();
    assert_eq!(
        bodies,
        [
            &json!({
                "pattern": r"fn helper_\w+",
                "context": {"packages":[{"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"}],"runtimes":[{"runtime":"rust"}]},
                "packages": [{"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"}],
                "include": {"source": true}
            }),
            &json!({
                "pattern": r"fn \w*beacon",
                "context": {"packages":[{"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"}],"runtimes":[{"runtime":"rust"}]},
                "packages": [{"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"}]
            }),
        ]
    );
    assert!(
        requests
            .iter()
            .all(|request| request.uri.ends_with("page=1&max_results=200")),
        "{requests:#?}"
    );
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A pattern the server refuses spends no global request: the project side reads, and
/// refuses, before the package side is asked.
#[tokio::test]
async fn a_refused_package_scoped_pattern_makes_no_global_request() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    let failure = failed_call(
        client
            .call_tool(tool_request(
                "search_retrieval",
                &json!({"pattern": "beacon(", "scope": "global"}),
            ))
            .await,
    )?;
    assert_eq!(failure.code, ErrorCode::InvalidRequest, "{}", failure.text);
    assert!(fixture.requests().await.is_empty());
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn local_file_and_map_reads_make_no_global_request() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n",
        fixture.endpoint
    );
    let (directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "pub fn local_beacon() {}\n"),
        ],
        Some(configuration),
    )
    .await?;
    let _ = search_symbols(&client, json!({"target":"symbol", "query":"local_beacon"})).await?;
    let _ = call_tool(
        &client,
        "search",
        json!({"query":"local_beacon","scope":"global","target":"file"}),
    )
    .await?;
    let _ = client
        .read_resource(ReadResourceRequestParams::new("rift://map".to_owned()))
        .await?;
    assert!(fixture.requests().await.is_empty());
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A remote page that fails validation fails the whole search.
#[tokio::test]
async fn invalid_remote_page_fails_the_whole_search() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::InvalidIdentity).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    for target in [Some("symbol"), None] {
        let mut args = json!({"query":"beacon","scope":"all"});
        if let Some(target) = target {
            args["target"] = json!(target);
        }
        let failure = failed_call(
            client
                .call_tool(tool_request("search_retrieval", &args))
                .await,
        )?;
        assert_eq!(
            failure.code,
            if target.is_some() {
                ErrorCode::InternalError
            } else {
                ErrorCode::TemporarilyUnavailable
            },
            "{}",
            failure.text
        );
    }
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A cached global failure fails later reads without another request.
#[tokio::test]
async fn a_cached_invalid_page_fails_without_another_request() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::InvalidIdentity).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\nfailure_ttl = \"1h\"\n\n\
         {DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    let request = json!({"target":"symbol", "query":"beacon", "scope":"all"});
    let first = failed_call(
        client
            .call_tool(tool_request("search_retrieval", &request))
            .await,
    )?;
    assert_eq!(first.code, ErrorCode::InternalError, "{}", first.text);
    let sent = fixture.requests().await.len();
    let later = failed_call(
        client
            .call_tool(tool_request("search_retrieval", &request))
            .await,
    )?;
    assert_eq!(
        later.code,
        ErrorCode::TemporarilyUnavailable,
        "{}",
        later.text
    );
    assert_eq!(
        fixture.requests().await.len(),
        sent,
        "a cached failure sends no request"
    );
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A refused capability response fails the whole search.
#[tokio::test]
async fn refused_capabilities_fail_the_whole_search() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        capabilities_problem: Some(StatusCode::INTERNAL_SERVER_ERROR),
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"10s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let (_directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "pub fn local_beacon() {}\n"),
        ],
        Some(configuration),
    )
    .await?;
    let request = json!({"target":"symbol", "query":"local_beacon", "scope":"all"});
    let failure = failed_call(
        client
            .call_tool(tool_request("search_retrieval", &request))
            .await,
    )?;
    assert_eq!(
        failure.code,
        ErrorCode::TemporarilyUnavailable,
        "{}",
        failure.text
    );
    let requested: Vec<String> = fixture
        .requests()
        .await
        .into_iter()
        .map(|request| request.uri)
        .collect();
    assert_eq!(
        requested,
        ["/rift/rest/v1/stats"],
        "the refused capability discovery ends the global read"
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Package facts are served for the current tree alone, so a `scope` past `local` beside
/// `rev` refuses naming `scope`.
#[tokio::test]
async fn a_revision_search_with_a_global_scope_refuses_invalid_request() -> TestResult {
    let (directory, client, server_task) =
        served_workspace(&[("src/lib.rs", "pub fn local_beacon() {}\n")], None).await?;
    // A committed baseline, so `main` resolves and the scope rule is what refuses; the
    // workspace database stays out of the commit.
    fs::write(directory.path().join(".gitignore"), ".rift/\n")?;
    rift_history::fixture::init(directory.path());
    rift_history::fixture::commit_all(directory.path(), "fixture baseline");
    call_tool(&client, "search", json!({"query": "local_beacon"})).await?;

    let failure = failed_call(
        client
            .call_tool(tool_request(
                "search_retrieval",
                &json!({"query": "local_beacon", "scope": "all", "revision": "main"}),
            ))
            .await,
    )?;
    assert_eq!(failure.code, ErrorCode::InvalidRequest, "{}", failure.text);
    assert!(
        failure.message.contains("scope"),
        "the refusal names the field: {}",
        failure.message
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Each kind of entry no public registry serves answers with `package_unavailable` and the
/// sentence naming the capability Rift does not have yet: a path outside the workspace and
/// a git repository link the issue collecting demand for them, a private registry and a
/// URL link none. A path dependency inside the workspace is project source and answers
/// nothing, and a disabled global API says so once.
#[tokio::test]
async fn a_disabled_global_api_names_every_unserved_kind_and_leaves_project_source_out()
-> TestResult {
    let manifest = "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                    [dependencies]\ninner = { path = \"crates/inner\" }\n\
                    outside = { path = \"../outside-probe\" }\n\
                    sourced = { git = \"https://example.test/sourced\" }\n\
                    private = { version = \"0.6\", registry = \"internal\" }\n";
    let lockfile = "version = 4\n\n\
                    [[package]]\nname = \"inner\"\nversion = \"0.1.0\"\n\n\
                    [[package]]\nname = \"outside\"\nversion = \"0.2.0\"\n\n\
                    [[package]]\nname = \"private\"\nversion = \"0.6.1\"\n\
                    source = \"registry+https://registry.example.test/index\"\n\n\
                    [[package]]\nname = \"private\"\nversion = \"0.6.1\"\n\
                    source = \"registry+https://registry.foreign.test/index\"\n\n\
                    [[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n\n\
                    [[package]]\nname = \"sourced\"\nversion = \"0.3.0\"\n\
                    source = \"git+https://example.test/sourced#0123456789abcdef\"\n";
    let (directory, client, server_task) = served_workspace(
        &[
            ("Cargo.toml", manifest),
            ("Cargo.lock", lockfile),
            ("src/lib.rs", "pub fn local_beacon() {}\n"),
            (
                "crates/inner/Cargo.toml",
                "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("crates/inner/src/lib.rs", "pub fn inner_beacon() {}\n"),
            (
                "package.json",
                "{\"dependencies\":{\"tarball\":\"https://example.test/tarball-1.0.0.tgz\"}}\n",
            ),
        ],
        None,
    )
    .await?;

    let (answer, logged_warnings) = ReadDiagnostics::observe(search_symbols(
        &client,
        json!({"target":"symbol", "query":"local_beacon","scope":"all"}),
    ))
    .await?;

    assert_eq!(
        answer["results"][0]["hit"]["symbol"]["name"],
        "local_beacon"
    );
    assert_unserved_dependency_warnings(&answer, &logged_warnings);
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

fn assert_unserved_dependency_warnings(answer: &Value, warnings: &[Value]) {
    let disabled: Vec<&Value> = warnings
        .iter()
        .filter(|warning| warning["code"] == "global_access_disabled")
        .collect();
    assert_eq!(disabled, [&json!({"code": "global_access_disabled"})]);
    let unavailable: Vec<(String, String, String)> = warnings
        .iter()
        .filter(|warning| warning["code"] != "global_access_disabled")
        .map(|warning| {
            (
                warning["entry"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                warning["entry"]["availability"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                warning["reason"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let upvote = |issue: u32| {
        format!(
            "If you're interested in this capability, please upvote it at \
             https://github.com/volarized/rift/issues/{issue}."
        )
    };
    let expected = [
        (
            "outside",
            "path",
            format!(
                "Currently rift doesn't support indexing dependencies by path. {}",
                upvote(392)
            ),
        ),
        (
            "private",
            "registry_unresolved",
            "Package registry endpoint is unresolved.".to_owned(),
        ),
        (
            "private",
            "private_registry",
            "Currently rift doesn't support indexing dependencies from private registries."
                .to_owned(),
        ),
        (
            "private",
            "private_registry",
            "Currently rift doesn't support indexing dependencies from private registries."
                .to_owned(),
        ),
        (
            "sourced",
            "git",
            format!(
                "Currently rift doesn't support indexing dependencies from git repositories. {}",
                upvote(393)
            ),
        ),
        (
            "tarball",
            "url",
            "Currently rift doesn't support indexing dependencies from URLs.".to_owned(),
        ),
    ]
    .map(|(name, availability, reason)| (name.to_owned(), availability.to_owned(), reason));
    assert_eq!(unavailable, expected, "{answer:#}");
    assert_distinct_registry_observations(warnings, answer);
    assert!(
        warnings
            .iter()
            .all(|warning| warning["entry"]["name"] != "inner"),
        "a path dependency inside the workspace is project source: {warnings:#?}"
    );
}

fn assert_distinct_registry_observations(warnings: &[Value], answer: &Value) {
    let private: Vec<&Value> = warnings
        .iter()
        .filter(|warning| warning["entry"]["name"] == "private")
        .map(|warning| &warning["entry"])
        .collect();
    assert_eq!(
        private,
        [
            &json!({
                "manager": "cargo",
                "name": "private",
                "requirement": "0.6",
                "availability": "registry_unresolved"
            }),
            &json!({
                "manager": "cargo",
                "registry": "registry.example.test/index",
                "name": "private",
                "version": "0.6.1",
                "availability": "private_registry"
            }),
            &json!({
                "manager": "cargo",
                "registry": "registry.foreign.test/index",
                "name": "private",
                "version": "0.6.1",
                "availability": "private_registry"
            })
        ],
        "an unresolved registry alias cannot identify the locked registry owner: {answer:#}"
    );
}

/// A served Rust workspace with no dependency of its own, under `configuration`.
async fn served_probe_workspace(configuration: String) -> TestResult<ServedWorkspace> {
    served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "pub fn local_beacon() {}\n"),
        ],
        Some(configuration),
    )
    .await
}

/// The package selections carried by reads, in arrival order.
async fn read_selections(fixture: &GlobalFixture) -> Vec<Vec<Value>> {
    fixture
        .requests()
        .await
        .into_iter()
        .filter_map(|request| request.body)
        .filter_map(|body| {
            body.pointer("/context/packages")
                .and_then(Value::as_array)
                .cloned()
        })
        .collect()
}

/// The entries of `entries` naming the `demo` package.
fn demo_entries(entries: &[Value]) -> Vec<&Value> {
    entries
        .iter()
        .filter(|entry| entry["name"] == "demo")
        .collect()
}

/// A package override replaces the importer version for one read; the next read uses the importer selection.
#[tokio::test]
async fn the_package_argument_replaces_a_context_version_for_one_read() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n\
         [[dependencies.packages]]\nmanager = \"cargo\"\nregistry = \"crates.io\"\nname = \"demo\"\nversion = \"0.9.0\"\n\n\
         [[dependencies.packages]]\nmanager = \"cargo\"\nregistry = \"crates.io\"\nname = \"absent\"\nversion = \"1.0.0\"\n",
        fixture.endpoint
    );
    let (directory, client, server_task) = served_probe_workspace(configuration).await?;

    for version in [None, Some("1.0.0"), None] {
        let mut request = json!({"target":"symbol", "query":"helper_beacon", "scope":"global"});
        if let Some(version) = version {
            request["packages"] = json!([{"manager":"cargo", "registry":"crates.io", "name":"demo", "version":version}]);
        }
        search_symbols(&client, request).await?;
        let selections = read_selections(&fixture).await;
        let latest = selections.last().ok_or("read selections recorded")?;
        let demo = demo_entries(latest);
        assert_eq!(demo.len(), 1);
        assert_eq!(demo[0]["version"], version.unwrap_or("0.9.0"));
        assert!(latest.iter().any(|entry| entry["name"] == "absent"));
    }
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// An unpinned package adds an owner whose default release is selected by the catalog.
#[tokio::test]
async fn the_package_argument_adds_a_package_the_context_lacks() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n",
        fixture.endpoint
    );
    let (directory, client, server_task) = served_probe_workspace(configuration).await?;

    let answer = call_tool(
        &client,
        "search",
        json!({
            "query": "helper_beacon",
            "scope": "all",
            "packages": [{"manager": "cargo", "registry": "crates.io", "name": "demo"}]
        }),
    )
    .await?;
    assert!(
        answer["results"]
            .as_array()
            .is_some_and(|results| results.iter().any(|hit| hit["unit"] == COLLECTED_UNIT)),
        "{answer:#}"
    );

    let selections = read_selections(&fixture).await;
    assert!(!selections.is_empty());
    for selection in selections {
        assert_eq!(
            demo_entries(&selection),
            [&json!({"manager":"cargo", "registry":"crates.io", "name":"demo"})]
        );
    }
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A read the server refuses spends no global request, whichever route it takes: the page
/// arguments are accepted and the project side reads before the package side is asked, so
/// a zero `limit` is refused, never paged.
#[tokio::test]
async fn a_refused_package_scoped_read_makes_no_global_request() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    let ready = workspace_client::query::retrieval(&serde_json::from_value(json!({
        "query": "beacon"
    }))?)?;
    workspace_client::query_after_population(&client, &ready).await?;
    let refused = [
        (
            "search",
            json!({"query": "SELECT ?hit { SERVICE :search { ?hit :query 'beacon'; :pattern 'beacon'; :scope 'all'; :index ?index } }"}),
            "field pattern",
        ),
        (
            "search",
            json!({"query": "SELECT ?hit { SERVICE :search { ?hit :query 'beacon'; :scope 'all'; :max_results 0; :index ?index } }"}),
            "field max_results",
        ),
        (
            "search",
            json!({"query": "SELECT ?hit { SERVICE :search { ?hit :query 42; :scope 'all'; :index ?index } }"}),
            "retrieval query, pattern and context must be string literals",
        ),
        (
            "search",
            json!({"query": "SELECT ?hit { SERVICE :search { ?hit :pattern 'beacon'; :scope 'all'; :max_results 0; :index ?index } }"}),
            "field max_results",
        ),
        ("symbols", json!({"symbol": "invalid"}), "symbol"),
    ];
    for (tool, request, diagnostic) in refused {
        let failure = failed_call(client.call_tool(tool_request(tool, &request)).await)
            .map_err(|error| format!("{tool} request {request}: {error}"))?;
        assert_eq!(
            failure.code,
            ErrorCode::InvalidRequest,
            "{request}: {}",
            failure.text
        );
        assert!(
            failure.message.contains(diagnostic),
            "{request}: {}",
            failure.message
        );
    }
    assert!(fixture.requests().await.is_empty());
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A selection past the advertised bound refuses the global lane as one read.
#[tokio::test]
async fn an_advertised_entry_bound_below_the_client_bound_refuses_the_read() -> TestResult {
    use std::fmt::Write as _;

    let advertised = 3;
    let fixture = GlobalFixture::start_with(FixtureOptions {
        dependency_entries_max: advertised,
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"10s\"\ntimeouts.connect = \"100ms\"\n",
        fixture.endpoint
    );
    let mut lockfile =
        "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n".to_owned();
    for index in 0..5 {
        write!(
            lockfile,
            "\n[[package]]\nname = \"pkg-{index:05}\"\nversion = \"1.0.0\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        )?;
    }
    let (directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("Cargo.lock", lockfile.as_str()),
            ("src/lib.rs", "pub fn local_beacon() {}\n"),
        ],
        Some(configuration),
    )
    .await?;

    let request = json!({
        "query": "helper_beacon",
        "scope": "global",
        "packages": [{"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"}]
    });
    let failure = failed_call(
        client
            .call_tool(tool_request("search_retrieval", &request))
            .await,
    )?;
    assert_eq!(
        failure.code,
        ErrorCode::TemporarilyUnavailable,
        "{}",
        failure.text
    );
    let requests = fixture.requests().await;
    assert_eq!(requests.len(), 1, "{requests:#?}");
    assert!(requests[0].uri.ends_with("/v1/stats"));
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Requested selections past the advertised bound refuse the global lane as one read.
#[tokio::test]
async fn an_advertised_entry_bound_below_the_requested_count_refuses_the_read() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        dependency_entries_max: 1,
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"10s\"\ntimeouts.connect = \"100ms\"\n",
        fixture.endpoint
    );
    let registry = "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    let lockfile = format!(
        "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n\n\
         [[package]]\nname = \"pkg-00000\"\nversion = \"1.0.0\"\n{registry}\n\
         [[package]]\nname = \"pkg-00001\"\nversion = \"1.0.0\"\n{registry}"
    );
    let (directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("Cargo.lock", lockfile.as_str()),
            ("src/lib.rs", "pub fn local_beacon() {}\n"),
        ],
        Some(configuration),
    )
    .await?;

    let request = json!({
        "query": "helper_beacon",
        "scope": "global",
        "packages": [
            {"manager": "cargo", "registry": "crates.io", "name": "zlib", "version": "1.3.1"},
            {"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"}
        ]
    });
    let failure = failed_call(
        client
            .call_tool(tool_request("search_retrieval", &request))
            .await,
    )?;
    assert_eq!(
        failure.code,
        ErrorCode::TemporarilyUnavailable,
        "{}",
        failure.text
    );
    let requests = fixture.requests().await;
    assert_eq!(requests.len(), 1, "{requests:#?}");
    assert!(requests[0].uri.ends_with("/v1/stats"));
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A requested owner past the context bound refuses the global lane as one read.
#[tokio::test]
async fn a_requested_package_past_the_entry_bound_refuses_the_read() -> TestResult {
    use std::fmt::Write as _;

    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"10s\"\ntimeouts.connect = \"100ms\"\n",
        fixture.endpoint
    );
    let bound = rift_dependency::PACKAGES_MAX;
    let mut lockfile =
        "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n".to_owned();
    for index in 0..bound {
        write!(
            lockfile,
            "\n[[package]]\nname = \"pkg-{index:05}\"\nversion = \"1.0.0\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        )?;
    }
    let (directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("Cargo.lock", lockfile.as_str()),
            ("src/lib.rs", "pub fn local_beacon() {}\n"),
        ],
        Some(configuration),
    )
    .await?;
    let answer = client
        .read_resource(ReadResourceRequestParams::new("rift://map".to_owned()))
        .await?;
    let map = workspace_client::resource_json(&answer, "rift://map")?;
    assert!(map["packages"].as_array().is_some_and(|packages| {
        packages
            .iter()
            .any(|package| package["name"] == "pkg-00000")
    }));

    let request = json!({
        "query": "helper_beacon",
        "scope": "global",
        "packages": [{"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"}]
    });
    let failure = failed_call(
        client
            .call_tool(tool_request("search_retrieval", &request))
            .await,
    )?;
    assert_eq!(
        failure.code,
        ErrorCode::TemporarilyUnavailable,
        "{}",
        failure.text
    );
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A read requiring an unadvertised feature fails before any package read.
#[tokio::test]
async fn an_unadvertised_feature_fails_the_whole_search() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        withheld_features: &[
            "patterns",
            "documentation_search",
            "symbol_documentation",
            "sources",
        ],
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;

    for request in [
        json!({"pattern":"beacon","scope":"all"}),
        json!({"query":"beacon","scope":"all"}),
    ] {
        let failure = failed_call(
            client
                .call_tool(tool_request("search_retrieval", &request))
                .await,
        )?;
        assert_eq!(
            failure.code,
            ErrorCode::ConfigurationInvalid,
            "{}",
            failure.text
        );
    }
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A package declaration the global index matched inside its body, which the page names
/// with the `file_content` field and the `unknown` match class, answers as a `content`
/// match beside no global warning.
#[tokio::test]
async fn a_body_matched_package_declaration_answers_as_a_content_match() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let (directory, client, server_task) = served_probe_workspace(configuration).await?;

    let answer = call_tool(
        &client,
        "search",
        json!({"query": BODY_MATCH_QUERY, "scope": "global"}),
    )
    .await?;
    let package_hits: Vec<&Value> = answer["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|hit| hit["unit"] == COLLECTED_UNIT)
        .collect();
    assert_eq!(package_hits.len(), 1, "{answer:#}");
    assert_eq!(
        package_hits[0]["matched_by"],
        json!(["content"]),
        "{answer:#}"
    );
    assert!(
        !answer.to_string().contains("\"global_"),
        "the page passes the client: {answer:#}"
    );
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// `packages` beside a package-scoped `pattern` matches the pattern over the requested
/// release: a workspace depending on nothing names `demo` for one search, and the pattern
/// request carries it and answers its matches.
#[tokio::test]
async fn a_pattern_beside_packages_matches_the_requested_release() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n",
        fixture.endpoint
    );
    let (directory, client, server_task) = served_probe_workspace(configuration).await?;

    let answer = call_tool(
        &client,
        "search",
        json!({
            "pattern": r"fn helper_\w+",
            "scope": "global",
            "target": "all",
            "include": {"source": true},
            "packages": [{"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"}]
        }),
    )
    .await?;
    assert_eq!(
        answer["results"],
        helper_beacon_pattern_hits(),
        "{answer:#}"
    );

    let bodies: Vec<Value> = pattern_requests(&fixture)
        .await
        .into_iter()
        .filter_map(|request| request.body)
        .collect();
    assert_eq!(
        bodies,
        [json!({
            "pattern": r"fn helper_\w+",
            "context": {"packages":[{"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"}],"runtimes":[{"runtime":"rust"}]},
            "packages": [{"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"}],
            "include": {"source": true}
        })]
    );
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Exact original spelling wins before full-text frequency chooses a different spelling.
#[tokio::test]
async fn test_identifier_case_precedes_documentation_frequency() -> TestResult {
    let source = "/// searchHit searchHit searchHit searchHit\npub fn SearchHit() {}\npub fn searchHit() {}\n";
    let (_directory, client, server_task) =
        served_workspace(&[("src/lib.rs", source)], None).await?;
    let request = json!({"query": "searchHit", "max_results": 1, "include": {"source": true}});
    let answer = workspace_client::search_after_population(&client, &request).await?;
    assert_eq!(
        answer["results"][0]["hit"]["symbol"]["name"], "searchHit",
        "{answer:#}"
    );
    assert_eq!(
        answer["results"][0]["source"], "pub fn searchHit() {}",
        "{answer:#}"
    );
    let answer = call_tool(
        &client,
        "search",
        json!({"query": "searchHit", "max_results": 10}),
    )
    .await?;
    let wrong_case = answer["results"]
        .as_array()
        .ok_or("search carries results")?
        .iter()
        .find(|hit| hit["hit"]["symbol"]["name"] == "SearchHit")
        .ok_or("full-text search keeps the other spelling")?;
    assert!(
        wrong_case["matched_by"]
            .as_array()
            .is_some_and(|fields| fields.contains(&json!("documentation"))),
        "{answer:#}"
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Exact original spelling wins through MCP before a one-result page is selected (#597).
#[tokio::test]
async fn test_identifier_case_pairs_rank_exact_spelling_through_mcp() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::CasePairs).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let source = global_api::CASE_SOURCE;
    let (_directory, client, server_task) =
        served_workspace(
            &[
                (
                    "Cargo.toml",
                    "[package]\nname='case_pairs'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='src/lib.rs'\n",
                ),
                ("src/lib.rs", source),
            ],
            Some(configuration),
        )
        .await?;
    for scope in ["local", "global", "all"] {
        for name in [
            "SearchHit",
            "searchHit",
            "createProgram",
            "createprogram",
            "load_config",
            "Load_config",
            "Foo",
            "foo",
        ] {
            assert_original_identifier(&client, scope, name).await?;
        }
        let args = json!({"query": "SEARCHHIT", "scope": scope, "max_results": 10, "include": {"source": true}});
        let answer = call_tool(&client, "search", args).await?;
        let hits = answer["results"]
            .as_array()
            .ok_or("search carries results")?;
        let names: Vec<_> = hits
            .iter()
            .filter_map(|hit| hit["hit"]["symbol"]["name"].as_str())
            .collect();
        assert!(
            names.contains(&"SearchHit") && names.contains(&"searchHit"),
            "{answer:#}"
        );
    }
    for (query, identifiers) in [
        ("SearchHit and searchHit", ["SearchHit", "searchHit"]),
        ("Foo foo", ["Foo", "foo"]),
        ("foo Foo", ["foo", "Foo"]),
    ] {
        assert_identifier_request(&client, &fixture, query, identifiers).await?;
    }
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Both original spellings reach the package request in query order.
async fn assert_identifier_request(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    fixture: &GlobalFixture,
    query: &str,
    expected: [&str; 2],
) -> TestResult {
    let args = json!({"query": query, "scope": "global", "max_results": 10});
    let answer = call_tool(client, "search", args).await?;
    assert_eq!(
        answer["results"]
            .as_array()
            .ok_or("search carries results")?
            .len(),
        2,
        "{answer:#}"
    );
    let requests = search_requests(fixture).await;
    let identifiers = requests
        .iter()
        .filter_map(|request| request.body.as_ref())
        .find(|body| body["query"] == query && body["phase"] == "precise")
        .ok_or("both original candidates reach the global request")?;
    assert_eq!(identifiers["identifiers"], json!(expected));
    Ok(())
}

/// Checks search and symbol lookup spelling, source, range, and identity on one page.
async fn assert_original_identifier(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    scope: &str,
    name: &str,
) -> TestResult {
    let args =
        json!({"query": name, "scope": scope, "max_results": 1, "include": {"source": true}});
    let answer = call_tool(client, "search", args).await?;
    let hits = answer["results"]
        .as_array()
        .ok_or("search carries results")?;
    assert_eq!(hits.len(), 1, "{scope}: {answer:#}");
    let hit = &hits[0];
    assert_eq!(hit["hit"]["symbol"]["name"], name, "{scope}: {answer:#}");
    let expected_source = format!("pub fn {name}() {{}}");
    assert_eq!(hit["source"], expected_source, "{scope}: {answer:#}");
    let id = hit["hit"]["symbol"]["fqdn"]
        .as_str()
        .ok_or("symbol carries identity")?;
    let identity = rift_protocol::identity::SymbolAddress::parse(id)?;
    assert_eq!(identity.path().declarations(), [name], "{id}");
    Ok(())
}

/// Native validation accepts original candidates and package results (#597).
#[tokio::test]
async fn test_native_client_accepts_original_identifier_candidates() -> TestResult {
    use rift_cloud_client::{Config, GlobalClient, QueryTerm};
    let fixture = GlobalFixture::start(SymbolFixture::CasePairs).await?;
    let client = GlobalClient::new(Config {
        endpoint: fixture.endpoint.clone(),
        ..Config::default()
    })?;
    let mut request = case_search_request("SearchHit and searchHit")?;
    let page = client.search_packages(&request, 10, 1).await?;
    assert_eq!(page.items.len(), 2);
    for name in ["SearchHit", "searchHit", "createProgram", "load_config"] {
        request.query = Some(name.to_owned());
        request.terms = Some(vec![QueryTerm {
            text: name.to_owned(),
            phrase: false,
            prefix: false,
        }]);
        request.identifiers = Some(vec![name.to_owned()]);
        let page = client.search_packages(&request, 1, 1).await?;
        let hit = &page.items[0];
        let rift_protocol::read::SearchHitTarget::Symbol { symbol } = &hit.hit else {
            return Err("search returns a declaration".into());
        };
        assert_eq!(symbol.name, name);
        assert_eq!(
            hit.source.as_deref(),
            Some(format!("pub fn {name}() {{}}").as_str())
        );
    }
    Ok(())
}

/// Builds the package request from the same parser the MCP path uses.
fn case_search_request(query: &str) -> TestResult<rift_cloud_client::PackageSearchRequest> {
    use rift_cloud_client::{PackageSearchRequest, PackageSearchRequestPhase, QueryTerm};
    let parsed = rift_ranking::ParsedQuery::parse(query)?;
    Ok(PackageSearchRequest {
        context: None,
        revision: None,
        registry: None,
        query: Some(query.to_owned()),
        terms: Some(
            parsed
                .members()
                .iter()
                .map(|member| QueryTerm {
                    text: member.text().to_owned(),
                    phrase: member.is_phrase(),
                    prefix: false,
                })
                .collect(),
        ),
        identifiers: Some(
            parsed
                .candidates()
                .iter()
                .map(|candidate| candidate.text().to_owned())
                .collect(),
        ),
        include: Some(rift_cloud_client::PackageSearchRequestInclude {
            source: Some(true),
            providers: None,
        }),
        packages: Some(vec![rift_cloud_client::PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "demo".to_owned(),
            version: "1.0.0".to_owned(),
        }]),
        phase: Some(PackageSearchRequestPhase::Precise),
        target: None,
        traversal: None,
        view: None,
    })
}

/// Qualified-name comparison keeps original spelling through the local caller surface (#597).
#[tokio::test]
async fn test_qualified_identifier_case_ranks_original_spelling() -> TestResult {
    let source =
        "pub struct Vault;\nimpl Vault { pub fn createProgram() {} pub fn createprogram() {} }\n";
    let (_directory, client, server_task) =
        served_workspace(&[("src/lib.rs", source)], None).await?;
    for name in ["createProgram", "createprogram"] {
        let args = json!({"query": format!("Vault::{name}"), "max_results": 1, "include": {"source": true}});
        let answer = call_tool(&client, "search", args).await?;
        assert_eq!(
            answer["results"][0]["hit"]["symbol"]["name"], name,
            "{answer:#}"
        );
        assert_eq!(
            answer["results"][0]["source"],
            format!("pub fn {name}() {{}}"),
            "{answer:#}"
        );
    }
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn test_served_package_reads_apply_workspace_request_opt_out() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[telemetry]\ndisabled = true\n[global]\nendpoint = \"{}\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (_directory, client, server_task) = workspace.served;
    let answer = search_symbols(
        &client,
        json!({"query": "beacon", "target": "symbol", "scope": "global"}),
    )
    .await?;
    assert!(
        !answer["results"]
            .as_array()
            .ok_or("results list")?
            .is_empty()
    );
    let requests = fixture.requests().await;
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|request| request.telemetry_disabled));
    assert!(
        requests
            .iter()
            .all(|request| request.uri.starts_with("/rift/rest/v1/"))
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn an_exact_global_query_refuses_conflicting_release_pins_before_http() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint,
    );
    let (_directory, client, server_task) = served_probe_workspace(configuration).await?;
    let id = global_api::collected_identity(SymbolFixture::Valid, "beacon");
    {
        let context = "package=pkg:cargo/demo@2.0.0";
        let answer = call_retrying_acceptance(&client, tool_request("search", &json!({
            "query": format!("SELECT ?kind {{ ?element a :SyntaxElement; :of <{}>; :kind ?kind }}", workspace_client::symbol_request(&id)?["symbol"].as_str().ok_or("public address")?),
            "context":context,
        }))).await?;
        assert_eq!(answer["outcome"], "unavailable", "{answer:#}");
        assert_eq!(answer["reason"], "selection", "{answer:#}");
    }
    assert!(!fixture.requests().await.iter().any(|request| {
        request.uri.ends_with("/v1/symbols") || request.uri.ends_with("/v1/sources")
    }));
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn pattern_graph_acquisitions_preserve_publications_for_hits_and_misses() -> TestResult {
    for empty in [false, true] {
        for changed in [false, true] {
            let second = if empty { "missing_pattern" } else { "beacon" };
            let fixture = GlobalFixture::start_with(FixtureOptions {
                changed_pattern: changed.then_some(second),
                edges: EdgeFixture::Outgoing,
                ..Default::default()
            })
            .await?;
            let configuration = format!(
                "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\ntimeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n",
                fixture.endpoint
            );
            let configuration = format!("{configuration}\n{DEMO_PACKAGE}");
            let (_directory, client, server_task) = served_probe_workspace(configuration).await?;
            let packages = json!([{"manager":"cargo", "registry":"crates.io", "name":"demo", "version":"1.0.0"}]).to_string();
            let statement = format!(
                "SELECT ?symbol {{ SERVICE :search {{ ?one :pattern 'helper_beacon'; :scope 'global'; :packages '{packages}'^^rdf:JSON; :target 'symbol'; :symbol ?symbol }} SERVICE :search {{ ?two :pattern '{second}'; :scope 'global'; :packages '{packages}'^^rdf:JSON; :target 'symbol'; :symbol ?symbol }} }}"
            );
            let answer = call_retrying_acceptance(
                &client,
                tool_request("search", &json!({"query":statement})),
            )
            .await?;
            if changed {
                assert_eq!(answer["reason"], "read_failed", "{answer:#}");
            } else {
                assert!(answer.get("answer").is_some(), "{answer:#}");
                assert_eq!(
                    answer["answer"]["bindings"]
                        .as_array()
                        .expect("bindings")
                        .len(),
                    usize::from(!empty),
                    "{answer:#}"
                );
            }
            assert_eq!(pattern_requests(&fixture).await.len(), 2);
            let owner = global_api::collected_identity(SymbolFixture::Valid, "beacon");
            let public = workspace_client::symbol_request(&owner)?;
            let seed = public["symbol"].as_str().ok_or("public address")?;
            let statement = format!(
                "SELECT ?symbol {{ <{seed}> :contains ?callee . ?callee :name ?name . SERVICE :search {{ ?hit :pattern '{second}'; :scope 'global'; :target 'symbol'; :symbol ?symbol . ?symbol :name ?name }} }}"
            );
            let context = json!(package_context());
            let answer = call_retrying_acceptance(
                &client,
                tool_request("search", &json!({"query":statement, "context":context})),
            )
            .await?;
            if changed {
                assert_eq!(answer["reason"], "read_failed", "{answer:#}");
            } else {
                assert!(answer.get("answer").is_some(), "{answer:#}");
                assert_eq!(
                    answer["answer"]["bindings"]
                        .as_array()
                        .expect("bindings")
                        .len(),
                    usize::from(!empty),
                    "{answer:#}; requests={:?}",
                    fixture.requests().await
                );
            }
            assert_eq!(pattern_requests(&fixture).await.len(), 3);
            assert!(fixture.requests().await.iter().any(|request| {
                request
                    .uri
                    .split('?')
                    .next()
                    .is_some_and(|path| path.ends_with("/edges"))
            }));
            client.cancel().await?;
            server_task.await?;
        }
    }
    Ok(())
}

/// Selects public addresses from the importer's pinned package contribution.
fn package_edges_request(ids: &[String]) -> TestResult<Value> {
    let addresses = ids
        .iter()
        .map(|id| workspace_client::symbol_request(id).map(|request| request["symbol"].clone()))
        .collect::<Result<Vec<_>, _>>()?;
    let request = json!({"symbol": addresses,
        "source": "rift://source?namespace=cargo&registry=crates.io&package=demo&path=src/lib.rs",
        "direction": "out"});
    let _: rift_protocol::mcp_edges::EdgesParams = serde_json::from_value(request.clone())?;
    Ok(request)
}

fn assert_occurrence(entry: &Value, target: &Value) -> TestResult {
    let _: rift_protocol::mcp_edges::SymbolEdges = serde_json::from_value(entry.clone())?;
    let edge = &entry["edges"]["out"]["items"][0];
    assert_eq!(&edge["symbol"], target, "{entry:#}");
    assert_eq!(edge["kind"], "contains", "{entry:#}");
    assert!(edge["at"][0]["source"].is_string(), "{entry:#}");
    Ok(())
}

#[tokio::test]
async fn package_symbol_edges_name_their_outcome() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint,
    );
    let (_directory, client, server_task) = served_probe_workspace(configuration).await?;
    let ids = ["beacon", "absent_beacon"]
        .map(|name| global_api::collected_identity(SymbolFixture::Valid, name));
    let request = package_edges_request(&ids)?;
    let failure = failed_call(client.call_tool(tool_request("edges", &request)).await)?;
    assert_eq!(
        failure.code,
        ErrorCode::CapabilityUnavailable,
        "{}",
        failure.text
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn package_symbol_edges_read_only_the_answered_release() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        edges: EdgeFixture::Outgoing,
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let (_directory, client, server_task) = served_probe_workspace(configuration).await?;
    let id = global_api::collected_identity(SymbolFixture::Valid, "beacon");
    let target = global_api::collected_identity(SymbolFixture::Valid, "helper_beacon");
    let request = package_edges_request(std::slice::from_ref(&id))?;
    let answer = call_tool(&client, "edges", request.clone()).await?;
    assert_eq!(answer["symbols"][0]["symbol"], request["symbol"][0]);
    assert_occurrence(
        &answer["symbols"][0],
        &workspace_client::symbol_request(&target)?["symbol"],
    )?;
    let requests = fixture.requests().await;
    let edges = requests
        .iter()
        .filter(|request| {
            request
                .uri
                .split('?')
                .next()
                .is_some_and(|path| path.ends_with("/v1/edges"))
        })
        .filter_map(|request| request.body.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(edges.len(), 1, "{requests:#?}");
    assert_eq!(edges[0]["fqdn"], request["symbol"][0]);
    assert_eq!(edges[0]["direction"], "out");
    assert_eq!(
        edges[0]["context"]["packages"],
        json!([{"manager":"cargo", "registry":"crates.io", "name":"demo", "version":"1.0.0"}])
    );
    let symbols = requests
        .iter()
        .filter(|request| request.uri.ends_with("/v1/symbols"))
        .filter_map(|request| request.body.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(symbols.len(), 1);
    assert_eq!(symbols[0]["revision"], "pkg:cargo/demo@1.0.0");
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_refused_release_fails_the_whole_edge_list() -> TestResult {
    let refused = &global_api::NAMED_POSITIONS[0];
    let fixture = GlobalFixture::start_with(FixtureOptions {
        refused_symbol: Some(refused),
        edges: EdgeFixture::Outgoing,
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let (_directory, client, server_task) = served_probe_workspace(configuration).await?;
    let ids = [
        global_api::named_identity(refused),
        global_api::collected_identity(SymbolFixture::Valid, "beacon"),
    ];
    let mut args = package_edges_request(&ids)?;
    args.as_object_mut()
        .ok_or("request object")?
        .remove("source");
    args["context"] = json!("package=pkg:cargo/demo@1.0.0");
    let failure = failed_call(client.call_tool(tool_request("edges", &args)).await)?;
    assert_eq!(
        failure.code,
        ErrorCode::TemporarilyUnavailable,
        "{}",
        failure.text
    );
    let mut single = args.clone();
    single["symbol"] = args["symbol"][0].clone();
    let failure = failed_call(client.call_tool(tool_request("edges", &single)).await)?;
    assert_eq!(failure.code, ErrorCode::InvalidRequest, "{}", failure.text);
    let exact = fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| request.uri.ends_with("/v1/symbols"))
        .filter_map(|request| request.body)
        .map(|body| body["fqdn"].clone())
        .collect::<Vec<_>>();
    assert_eq!(exact, [args["symbol"].clone(), single["symbol"].clone()]);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_package_read_names_the_release_the_workspace_pins() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        edges: EdgeFixture::Outgoing,
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\ntimeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let workspace = served_dependent_workspace(Some(&configuration)).await?;
    let (directory, client, server_task) = workspace.served;
    let id = global_api::collected_identity(SymbolFixture::Valid, "beacon");
    let request = package_edges_request(std::slice::from_ref(&id))?;
    let read = call_tool(&client, "edges", request).await?;
    let release = "pkg:cargo/demo@1.0.0";
    assert!(
        !read["symbols"][0]["edges"]["out"]["items"]
            .as_array()
            .ok_or("edges")?
            .is_empty()
    );
    let sources = read["symbols"][0]["edges"]["out"]["items"]
        .as_array()
        .ok_or("edges")?
        .iter()
        .flat_map(|item| item["at"].as_array().into_iter().flatten())
        .map(|at| &at["source"])
        .collect::<Vec<_>>();
    assert!(
        sources.iter().all(|source| source
            .as_str()
            .is_some_and(|uri| uri.contains("revision=1.0.0"))),
        "{read:#}"
    );
    let asked = fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| request.uri.ends_with("/v1/symbols"))
        .filter_map(|request| request.body)
        .map(|body| body["revision"].clone())
        .collect::<Vec<_>>();
    assert_eq!(asked, [json!(release)]);
    // The source names the package alone; the workspace's pin selects the release.
    let package = rift_protocol::identity::SourceAddress::parse(
        "rift://source?namespace=cargo&package=demo&path=src/lib.rs",
    )?;
    let pinned = rift_protocol::identity::SourceAddress::parse(
        "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs",
    )?;
    let entry = workspace_client::follow_release_symbol(
        &client,
        &id,
        &package,
        &pinned,
        BEACON_RANGE,
        "pub fn beacon() {}",
    )
    .await?;
    assert_eq!(entry["name"], "beacon", "{entry}");
    let absent = workspace_client::symbol_request(&global_api::collected_identity(
        SymbolFixture::Valid,
        "absent",
    ))?["symbol"]
        .clone();
    let missing = call_tool(
        &client,
        "symbols",
        json!({"symbol": absent, "source": pinned}),
    )
    .await?;
    assert_eq!(
        missing["symbols"],
        json!([{"symbol": absent, "sources": [], "closest": []}]),
        "{missing:#}"
    );
    // A revision resolves inside Git, so the workspace commits its files on `main`.
    rift_history::fixture::init(directory.path());
    rift_history::fixture::commit_all(directory.path(), "head");
    let at_revision = failed_call(
        client
            .call_tool(tool_request(
                "symbols",
                &json!({"symbol": absent, "source": pinned, "context": "revision=main"}),
            ))
            .await,
    )?;
    assert_eq!(
        at_revision.code,
        ErrorCode::InvalidRequest,
        "{}",
        at_revision.text
    );
    drop(directory);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_package_edges_list_keeps_read_entries_beside_a_missing_symbol() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        edges: EdgeFixture::Outgoing,
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let (_directory, client, server_task) = served_probe_workspace(configuration).await?;
    let ids = ["helper_beacon", "absent", "beacon"]
        .map(|name| global_api::collected_identity(SymbolFixture::Valid, name));
    let request = package_edges_request(&ids)?;
    let answer = call_retrying_acceptance(&client, tool_request("edges", &request)).await?;
    let Some([first, missing, last]) = answer["symbols"].as_array().map(Vec::as_slice) else {
        return Err(format!("one entry per symbol: {answer:#}").into());
    };
    assert_eq!(first["symbol"], request["symbol"][0]);
    assert_occurrence(first, &request["symbol"][0])?;
    assert_eq!(missing["symbol"], request["symbol"][1]);
    assert_eq!(missing["edges"]["out"], json!({"total": 0, "items": []}));
    assert_eq!(last["symbol"], request["symbol"][2]);
    assert_occurrence(last, &request["symbol"][0])?;
    let requests = fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| request.uri.ends_with("/v1/symbols"))
        .filter_map(|request| request.body)
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 1, "{requests:#?}");
    assert_eq!(requests[0]["fqdn"], request["symbol"]);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_package_list_reads_each_release_with_one_request() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        edges: EdgeFixture::Outgoing,
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint
    );
    let (_directory, client, server_task) = served_probe_workspace(configuration).await?;
    let ids = ["beacon", "helper_beacon"]
        .map(|name| global_api::collected_identity(SymbolFixture::Valid, name));
    let request = package_edges_request(&ids)?;
    let answer = call_retrying_acceptance(&client, tool_request("edges", &request)).await?;
    let entries = answer["symbols"].as_array().ok_or("candidate entries")?;
    assert_eq!(entries.len(), 2);
    for (entry, expected) in entries
        .iter()
        .zip(request["symbol"].as_array().ok_or("addresses")?)
    {
        assert_eq!(&entry["symbol"], expected);
        assert!(
            !entry["edges"]["out"]["items"]
                .as_array()
                .ok_or("edges")?
                .is_empty(),
            "{answer:#}"
        );
    }
    let requests = fixture.requests().await;
    let symbols = requests
        .iter()
        .filter(|request| request.uri.ends_with("/v1/symbols"))
        .filter_map(|request| request.body.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(symbols.len(), 1, "{requests:#?}");
    assert_eq!(symbols[0]["fqdn"], request["symbol"]);
    let edges = requests
        .iter()
        .filter(|request| {
            request
                .uri
                .split('?')
                .next()
                .is_some_and(|path| path.ends_with("/v1/edges"))
        })
        .filter_map(|request| request.body.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(edges.len(), 1, "{requests:#?}");
    assert_eq!(edges[0]["fqdn"], request["symbol"]);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn source_selected_package_edges_keep_release_candidates_and_occurrences() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        edges: EdgeFixture::Outgoing,
        edge_ids_max: 1,
        ..FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n{DEMO_PACKAGE}",
        fixture.endpoint,
    );
    let (_directory, client, server_task) = served_probe_workspace(configuration).await?;
    let ids = ["beacon", "helper_beacon"]
        .map(|name| global_api::collected_identity(SymbolFixture::Valid, name));
    let addresses = ids
        .iter()
        .map(|id| workspace_client::symbol_request(id).map(|request| request["symbol"].clone()))
        .collect::<Result<Vec<_>, _>>()?;
    let answer = call_retrying_acceptance(&client, tool_request("edges", &json!({
        "symbol": addresses,
        "source": "rift://source?namespace=cargo&registry=crates.io&package=demo&path=src/lib.rs",
        "direction": "out"
    }))).await?;
    let symbols = answer["symbols"].as_array().ok_or("candidate entries")?;
    assert_eq!(symbols.len(), 2, "{answer}");
    for (entry, expected) in symbols.iter().zip(&addresses) {
        assert_eq!(&entry["symbol"], expected, "{answer}");
        let edge = &entry["edges"]["out"]["items"][0];
        assert!(edge["at"][0]["source"].is_string(), "{answer}");
        assert_eq!(edge["kind"], "contains", "{answer}");
    }
    let requests = fixture.requests().await;
    let symbols = requests
        .iter()
        .filter(|request| request.uri.ends_with("/v1/symbols"))
        .filter_map(|request| request.body.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(symbols.len(), 1, "{requests:#?}");
    assert_eq!(symbols[0]["fqdn"], json!(addresses));
    assert_eq!(symbols[0]["revision"], "pkg:cargo/demo@1.0.0");
    let edges = requests
        .iter()
        .filter(|request| request.uri.contains("/v1/edges"))
        .filter_map(|request| request.body.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(edges.len(), 2, "{requests:#?}");
    for id in &ids {
        assert_eq!(
            edges
                .iter()
                .filter(|body| body["fqdn"]
                    == workspace_client::symbol_request(id).expect("public address")["symbol"])
                .count(),
            1
        );
    }
    for body in edges {
        assert_eq!(
            body["context"]["packages"],
            json!([{"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"}])
        );
    }
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn source_selected_runtime_edges_name_an_unanswered_read() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n",
        fixture.endpoint
    );
    let (_directory, client, server_task) = served_probe_workspace(configuration).await?;
    let runtime = &global_api::NAMED_POSITIONS[0];
    let id = global_api::named_identity(runtime);
    let mut request = workspace_client::symbol_request(&id)?;
    request["source"] = json!(global_api::named_source(runtime));
    request["direction"] = json!("out");
    let failure = failed_call(client.call_tool(tool_request("edges", &request)).await)?;
    assert_eq!(
        failure.code,
        ErrorCode::CapabilityUnavailable,
        "{}",
        failure.text
    );
    let requests = fixture.requests().await;
    let symbols = requests
        .iter()
        .filter(|request| request.uri.ends_with("/v1/symbols"))
        .filter_map(|request| request.body.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(symbols.len(), 1, "{requests:#?}");
    assert_eq!(symbols[0]["revision"], global_api::named_release(runtime));
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn shared_empty_collection_passes_native_stats_validation() -> TestResult {
    let root = tempfile::tempdir()?;
    crate::global_api::configure_empty(root.path())?;
    let configuration = rift_server::load_configuration(root.path())?;
    let client = rift_cloud_client::GlobalClient::new(rift_cloud_client::Config::try_from(
        &configuration.global,
    )?)?;
    assert!(client.stats().await?.namespaces.is_empty());
    let page = client
        .search_packages(&case_search_request("beacon")?, 10, 1)
        .await?;
    assert!(page.items.is_empty());
    assert_eq!(page.pagination.total, 0);
    let symbols = serde_json::from_value(serde_json::json!({
        "fqdn":"rift://symbol/rust/demo#beacon", "revision":"pkg:cargo/demo@1.0.0"
    }))?;
    assert!(
        client.symbols_with_evidence(&symbols).await?.value.symbols[0]
            .candidates
            .is_empty()
    );
    let source = rift_protocol::identity::SourceAddress::parse(
        "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs",
    )?;
    let declarations = serde_json::from_value(serde_json::json!({
        "position_encoding":"utf-16", "positions":[{"unit":source,"line":0,"character":0}]
    }))?;
    let answer = client
        .find_declarations_with_evidence(&declarations)
        .await?;
    assert!(matches!(
        answer.value.results[0],
        rift_protocol::source_read::DeclarationPositionResult::Missing { .. }
    ));
    let answer = client
        .read_source_with_evidence(&rift_protocol::source_bytes::ReadSourceParams::bytes(
            source,
        ))
        .await?;
    assert!(matches!(
        answer.value,
        rift_protocol::source_bytes::ReadSourceResult::Unavailable(_)
    ));
    Ok(())
}

/// Writes the example project and its linked worktree before the server starts.
fn agent_skill_worktree(endpoint: &str) -> TestResult<(tempfile::TempDir, std::path::PathBuf)> {
    use rift_history::fixture::{commit_all, git, init};

    let directory = tempfile::tempdir()?;
    let main = directory.path().join("example-project");
    let agent = directory.path().join("agent-a");
    fs::create_dir_all(main.join("src"))?;
    init(&main);
    fs::write(
        main.join("Cargo.toml"),
        "[package]\nname = 'example-project'\nversion = '0.1.0'\n",
    )?;
    fs::write(
        main.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = '1.98.1'\n",
    )?;
    fs::write(
        main.join("src/lib.rs"),
        "pub fn load() { let _ = std::fs::read_to_string(\"a\"); }\n",
    )?;
    fs::write(
        main.join("rift.toml"),
        format!(
            "{}[global]\nenabled = true\nendpoint = {:?}\nattempts = 1\n",
            crate::hermetic_search::HERMETIC_TABLES,
            endpoint,
        ),
    )?;
    commit_all(&main, "add source files");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--detach",
            agent.to_str().ok_or("worktree path")?,
            "HEAD",
        ],
    );
    Ok((directory, agent))
}

/// The agent skill's global reads use the linked worktree's dependency and runtime context.
#[tokio::test]
async fn global_calls_from_the_agent_skill() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        symbol: SymbolFixture::Itoa,
        rust_standard_library: true,
        ..FixtureOptions::default()
    })
    .await?;
    let (_directory, agent) = agent_skill_worktree(&fixture.endpoint)?;
    let (client, task) = workspace_client::served_root_unsettled(&agent).await?;
    workspace_client::await_worktree_ready(&client, "worktree=agent-a").await?;

    let skill = include_str!("../../../plugins/claude/skills/rift/SKILL.md");
    let (_, section) = skill
        .split_once("## Look into a dependency or the standard library\n")
        .ok_or("dependency section")?;
    let (_, block) = section.split_once("```text\n").ok_or("call block")?;
    let (calls, _) = block.split_once("\n```").ok_or("end of call block")?;
    let mut answers = Vec::new();
    for call in calls.lines() {
        let (tool, arguments) = call.split_once(' ').ok_or("tool and arguments")?;
        let arguments: Value = serde_json::from_str(arguments)?;
        let answer = call_retrying_acceptance(&client, tool_request(tool, &arguments)).await?;
        answers.push((tool, answer));
    }
    let [
        ("symbols", library_answer),
        ("search", search_answer),
        ("symbols", package_answer),
    ] = answers.as_slice()
    else {
        return Err(format!("expected the three dependency calls, got {answers:?}").into());
    };

    let requests = fixture.requests().await;
    let package = "rift://symbol/rust/itoa#Buffer";
    let library = "rift://symbol/rust/std/fs#read_to_string";
    let rows = workspace_client::query::rows(search_answer)?;
    assert_eq!(rows.len(), 1, "{search_answer}");
    assert_eq!(workspace_client::query::iri(&rows[0], "s")?, package);

    for (answer, symbol, source, path) in [
        (
            library_answer,
            library,
            "namespace=stdlib",
            "core/src/fs.rs",
        ),
        (package_answer, package, "package=itoa", "src/lib.rs"),
    ] {
        assert_eq!(answer["symbols"][0]["symbol"], symbol, "{answer}");
        let place = &answer["symbols"][0]["sources"][0];
        assert!(
            place["source"]
                .as_str()
                .is_some_and(|uri| uri.contains(source)),
            "{answer}\n{requests:?}"
        );
        assert_eq!(place["path"], path, "{answer}");
    }
    assert!(
        requests
            .iter()
            .any(|request| request.path().ends_with("/search")
                && request
                    .body
                    .as_ref()
                    .is_some_and(|body| body["query"] == "Buffer"
                        && body["context"]["packages"]
                            == json!([{"manager":"cargo","registry":"crates.io","name":"itoa"}]))),
        "{requests:?}"
    );
    for (symbol, version) in [
        (package, "pkg:cargo/itoa@1.0.15"),
        (library, "pkg:stdlib/rust@1.98.1"),
    ] {
        assert!(
            requests
                .iter()
                .any(|request| request.path().ends_with("/symbols")
                    && request
                        .body
                        .as_ref()
                        .is_some_and(|body| body["revision"] == version && body["fqdn"] == symbol)),
            "{requests:?}"
        );
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}
