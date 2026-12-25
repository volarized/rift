//! Static edges to dependency and standard-library symbols through the public MCP client.

#[expect(
    dead_code,
    reason = "shared workspace helpers serve several integration suites"
)]
mod workspace_client;

#[allow(
    dead_code,
    reason = "the empty collection uses the shared global fixture"
)]
mod global_api;
mod hermetic_search;

use std::collections::BTreeSet;

use rift_protocol::query::QueryParams;
use serde_json::{Value, json};
use workspace_client::{TestResult, captured_seed, populated_answer, served_workspace};

type Client = rmcp::service::RunningService<rmcp::RoleClient, ()>;

async fn answer(client: &Client, query: &str) -> TestResult<Value> {
    Ok(answer_with_warnings(client, query).await?.0)
}

async fn answer_with_warnings(client: &Client, query: &str) -> TestResult<(Value, Vec<Value>)> {
    let params = QueryParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
        query: query.to_owned(),
        max_results: 100,
        ..QueryParams::default()
    };
    populated_answer(
        client,
        "search",
        &serde_json::to_value(crate::workspace_client::query::tool_params(&params)?)?,
    )
    .await
}

/// The `?to` column of one answered query.
fn targets(answer: &Value) -> TestResult<BTreeSet<String>> {
    workspace_client::query::rows(answer)?
        .iter()
        .map(|row| Ok(workspace_client::query::iri(row, "to")?.to_owned()))
        .collect()
}

/// Whether a warning states that edges of `kind` may be missing.
fn warns_of(warnings: &[Value], kind: &str) -> bool {
    warnings.iter().any(|warning| {
        warning["code"] == "edge_coverage_missing"
            && warning["kinds"]
                .as_array()
                .is_some_and(|kinds| kinds.contains(&json!(kind)))
    })
}

/// Requires `seed` to reach exactly `expected` over `predicate`, as a seeded walk and as
/// rows of the whole inventory.
async fn assert_edges(
    client: &Client,
    seed: &str,
    predicate: &str,
    expected: &[&str],
) -> TestResult {
    let expected = expected
        .iter()
        .map(|target| (*target).to_owned())
        .collect::<BTreeSet<_>>();
    let walk = answer(
        client,
        &format!("SELECT ?to {{ <{seed}> :{predicate} ?to }}"),
    )
    .await?;
    assert_eq!(
        targets(&walk)?,
        expected,
        "walk {seed} :{predicate}: {walk}"
    );
    let inventory = answer(
        client,
        &format!("SELECT ?to {{ ?from :{predicate} ?to FILTER(?from = <{seed}>) }}"),
    )
    .await?;
    assert_eq!(
        targets(&inventory)?,
        expected,
        "inventory {seed} :{predicate}: {inventory}"
    );
    Ok(())
}

#[tokio::test]
async fn test_rust_edges_name_crates_and_the_standard_library() -> TestResult {
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nserde_json = \"1\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod globbed;\npub mod shadow { pub struct Display; }\npub struct Task;\n\
             impl std::fmt::Display for Task {\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(\"\") }\n}\n\
             impl undeclared::Trait for Task {}\n\
             pub fn encode() -> String { serde_json::to_string(&1).unwrap_or_default() }\n\
             pub fn build() { let built: Vec<u8> = Vec::new(); }\n",
        ),
        (
            "src/globbed.rs",
            "use serde_json::*;\npub fn under() { to_string(&1); }\n",
        ),
    ];
    let (_directory, client, task) = served_workspace(&files, None).await?;
    captured_seed(&client, "encode", "src/lib.rs").await?;
    let display = "rift://symbol/rust/std/fmt#Display";
    let to_string = "rift://symbol/rust/serde_json#to_string";
    for (seed, predicate, expected) in [
        ("fixture#Task", "implements", display),
        ("fixture#encode", "calls", to_string),
        (
            "fixture#build",
            "calls",
            "rift://symbol/rust/alloc/vec#Vec/new",
        ),
        (
            "fixture/globbed",
            "imports",
            "rift://symbol/rust/serde_json",
        ),
    ] {
        let seed = format!("rift://symbol/rust/{seed}");
        assert_edges(&client, &seed, predicate, &[expected]).await?;
    }
    let (inventory, warnings) =
        answer_with_warnings(&client, "SELECT ?to { ?from :implements ?to }").await?;
    assert_eq!(targets(&inventory)?, BTreeSet::from([display.to_owned()]));
    assert!(warns_of(&warnings, "implements"), "{warnings:?}");
    // The name under the glob import stays without a target and is counted.
    let (_, warnings) = answer_with_warnings(&client, "SELECT ?to { ?from :calls ?to }").await?;
    assert!(warns_of(&warnings, "calls"), "{warnings:?}");
    let under = answer(
        &client,
        "ASK { <rift://symbol/rust/fixture/globbed#under> :calls ?to }",
    )
    .await?;
    assert_eq!(
        under["answer"],
        json!({"result":"boolean","value":false}),
        "{under}"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn test_python_edges_name_distributions_and_builtins() -> TestResult {
    let files = [
        (
            "pyproject.toml",
            "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['greeting==1.0.0']\n[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['app']\n",
        ),
        (
            "app.py",
            "import os.path\nfrom greeting.core import greet, Base\n\nclass Child(Base):\n    pass\n\n\
             def encode(items: Base):\n    greet()\n    count = len(items)\n    return os.path.join('a', 'b')\n",
        ),
    ];
    let (_directory, client, task) = served_workspace(&files, None).await?;
    captured_seed(&client, "encode", "app.py").await?;
    let greet = "rift://symbol/python/greeting/core#greet";
    let base = "rift://symbol/python/greeting/core#Base";
    let join = "rift://symbol/python/os/path#join";
    let cases: [(&str, &str, &[&str]); 4] = [
        ("app#Child", "extends", &[base]),
        (
            "app#encode",
            "calls",
            &[greet, join, "rift://symbol/python/builtins#len"],
        ),
        ("app#encode", "hasType", &[base]),
        ("app#encode", "reads", &["rift://symbol/python/os/path"]),
    ];
    for (seed, predicate, expected) in cases {
        let seed = format!("rift://symbol/python/{seed}");
        assert_edges(&client, &seed, predicate, expected).await?;
    }
    assert_edges(
        &client,
        "rift://symbol/python/app",
        "imports",
        &[greet, base, "rift://symbol/python/os/path"],
    )
    .await?;
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn test_typescript_edges_name_packages_and_node_modules() -> TestResult {
    let files = [
        (
            "package.json",
            "{\"name\":\"app\",\"version\":\"1.0.0\",\"dependencies\":{\"zod\":\"4.6.7\"}}",
        ),
        (
            "src/app.ts",
            "import { z, ZodType } from \"zod\";\nimport * as all from \"zod\";\nimport { readFileSync } from \"node:fs\";\n\
             export { ZodError as Failure } from \"zod\";\nexport { gone } from \"undeclared\";\n\
             export class Shape implements ZodType {}\n\
             export function encode(value: ZodType) { z.string(); all.parse(1); readFileSync(\"a\"); }\n",
        ),
        (
            "src/plain.mjs",
            "import { readFileSync } from \"fs\";\nexport function load() { readFileSync(\"a\"); }\n",
        ),
    ];
    let (_directory, client, task) = served_workspace(&files, None).await?;
    captured_seed(&client, "encode", "src/app.ts").await?;
    let zod = "rift://symbol/typescript/zod";
    let read_file = "rift://symbol/javascript/fs#readFileSync";
    let types = format!("{zod}#ZodType");
    let cases: [(&str, &str, &[&str]); 4] = [
        ("typescript/src/app#Shape", "implements", &[&types]),
        (
            "typescript/src/app#encode",
            "calls",
            &[
                &format!("{zod}#z/string"),
                &format!("{zod}#parse"),
                read_file,
            ],
        ),
        ("javascript/src/plain#load", "calls", &[read_file]),
        (
            "typescript/src/app",
            "imports",
            &[
                zod,
                &format!("{zod}#z"),
                &types,
                &format!("{zod}#ZodError"),
                read_file,
            ],
        ),
    ];
    for (seed, predicate, expected) in cases {
        let seed = format!("rift://symbol/{seed}");
        assert_edges(&client, &seed, predicate, expected).await?;
    }
    let (_, warnings) = answer_with_warnings(&client, "SELECT ?to { ?from :imports ?to }").await?;
    assert!(warns_of(&warnings, "imports"), "{warnings:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

const TASK_FILES: [(&str, &str); 3] = [
    (
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    ),
    ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.98.1\"\n"),
    (
        "src/lib.rs",
        "pub fn load() { let _ = std::fs::read_to_string(\"a\"); }\n",
    ),
];

const STD_READ: &str = "rift://symbol/rust/std/fs#read_to_string";
const CORE_READ: &str = "rift://symbol/rust/core/fs#read_to_string";

/// The standard library requests the fixture saw.
async fn standard_requests(fixture: &global_api::GlobalFixture) -> usize {
    fixture
        .requests()
        .await
        .iter()
        .filter(|request| request.uri.ends_with("/symbols"))
        .filter(|request| {
            request
                .body
                .as_ref()
                .is_some_and(|body| body.to_string().contains("/rust/std/"))
        })
        .count()
}

/// The `calls` symbols and the warnings of one `edges` read of `load`.
async fn load_edges(client: &Client) -> TestResult<(Vec<String>, Vec<Value>)> {
    let request = json!({
        "symbol": "rift://symbol/rust/fixture#load",
        "direction": "out",
    });
    let (answer, warnings) =
        workspace_client::ReadDiagnostics::observe(workspace_client::call_retrying_acceptance(
            client,
            workspace_client::tool_request("edges", &request),
        ))
        .await?;
    let items = answer["symbols"][0]["edges"]["out"]["items"]
        .as_array()
        .ok_or_else(|| format!("outgoing edges: {answer}"))?;
    let symbols = items
        .iter()
        .filter(|item| item["kind"] == "calls")
        .filter_map(|item| item["symbol"].as_str().map(str::to_owned))
        .collect();
    Ok((symbols, warnings))
}

async fn served_task(
    fixture: &global_api::GlobalFixture,
    server: &str,
) -> TestResult<(tempfile::TempDir, Client, tokio::task::JoinHandle<()>)> {
    let configuration = format!(
        "{server}[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         request_timeout = \"60s\"\nconnect_timeout = \"5s\"\n",
        fixture.endpoint
    );
    let workspace = served_workspace(&TASK_FILES, Some(configuration)).await?;
    captured_seed(&workspace.1, "load", "src/lib.rs").await?;
    Ok(workspace)
}

#[tokio::test]
async fn a_second_edges_read_sends_no_standard_library_request() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let (first, warnings) = load_edges(&client).await?;
    assert_eq!(first, [CORE_READ], "{warnings:?}");
    assert_eq!(standard_requests(&fixture).await, 1);
    let (second, warnings) = load_edges(&client).await?;
    assert_eq!(second, [CORE_READ], "{warnings:?}");
    assert_eq!(
        standard_requests(&fixture).await,
        1,
        "the second read is served from the held answer"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_held_standard_library_answer_leaves_the_rows_without_source_and_says_so() -> TestResult {
    let hold = std::time::Duration::from_secs(30);
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        hold: Some(global_api::Hold::Read(hold)),
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) =
        served_task(&fixture, "[server]\nreadiness_timeout = \"4s\"\n\n").await?;
    let started = tokio::time::Instant::now();
    let (symbols, warnings) = load_edges(&client).await?;
    assert!(started.elapsed() < hold, "the read deadline ends the wait");
    assert_eq!(symbols, [STD_READ], "{warnings:?}");
    assert!(warns_of(&warnings, "calls"), "{warnings:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The structured answer of one `edges` read of `load`.
async fn load_answer(client: &Client) -> TestResult<Value> {
    let request = json!({
        "symbol": "rift://symbol/rust/fixture#load",
        "direction": "out",
    });
    workspace_client::call_retrying_acceptance(
        client,
        workspace_client::tool_request("edges", &request),
    )
    .await
}

/// The `calls` row of an answer of `load_answer`.
fn calls_row(answer: &Value) -> TestResult<Value> {
    answer["symbols"][0]["edges"]["out"]["items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["kind"] == "calls"))
        .cloned()
        .ok_or_else(|| format!("a calls row: {answer}").into())
}

#[tokio::test]
async fn a_standard_library_row_names_its_file_and_release() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let answer = load_answer(&client).await?;
    let row = calls_row(&answer)?;
    assert_eq!(row["symbol"], CORE_READ, "{answer}");
    assert_eq!(row["path"], "core/src/fs.rs", "{answer}");
    assert_eq!(row["release"], "stdlib/rust@1.98.1", "{answer}");
    assert!(answer.get("warnings").is_none(), "{answer}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn with_the_global_index_off_the_row_has_no_place_and_the_answer_warns() -> TestResult {
    let configuration = "[global]\nenabled = false\n".to_owned();
    let workspace = served_workspace(&TASK_FILES, Some(configuration)).await?;
    captured_seed(&workspace.1, "load", "src/lib.rs").await?;
    let (_directory, client, task) = workspace;
    let answer = load_answer(&client).await?;
    let row = calls_row(&answer)?;
    assert!(
        row.get("path").is_none() && row.get("release").is_none(),
        "{answer}"
    );
    assert_eq!(
        answer["warnings"],
        json!([{"code": "global_access_disabled", "targets": 1}]),
        "{answer}"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_failed_standard_library_request_adds_its_warning_and_keeps_the_rows() -> TestResult {
    let configuration = "[global]\nenabled = true\nendpoint = \"http://127.0.0.1:9\"\n\
         attempts = 1\nrequest_timeout = \"5s\"\nconnect_timeout = \"1s\"\n"
        .to_owned();
    let workspace = served_workspace(&TASK_FILES, Some(configuration)).await?;
    captured_seed(&workspace.1, "load", "src/lib.rs").await?;
    let (_directory, client, task) = workspace;
    let answer = load_answer(&client).await?;
    let row = calls_row(&answer)?;
    assert_eq!(row["symbol"], STD_READ, "{answer}");
    assert!(
        row.get("path").is_none() && row.get("release").is_none(),
        "{answer}"
    );
    let warnings = answer["warnings"].as_array().ok_or("warnings")?;
    assert_eq!(warnings.len(), 1, "{answer}");
    assert!(
        warnings[0]["code"]
            .as_str()
            .is_some_and(|code| code.starts_with("global_")),
        "{answer}"
    );
    assert_eq!(warnings[0]["targets"], 1, "{answer}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn an_unavailable_global_index_keeps_the_rows_and_adds_its_warning() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        standard_library_problem: Some(axum::http::StatusCode::SERVICE_UNAVAILABLE),
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let answer = load_answer(&client).await?;
    let row = calls_row(&answer)?;
    assert_eq!(row["symbol"], STD_READ, "{answer}");
    assert!(
        row.get("path").is_none() && row.get("release").is_none(),
        "{answer}"
    );
    let warnings = answer["warnings"].as_array().ok_or("warnings")?;
    assert_eq!(warnings.len(), 1, "{answer}");
    assert_eq!(warnings[0]["targets"], 1, "{answer}");
    assert!(
        warnings[0]["code"]
            .as_str()
            .is_some_and(|code| code.starts_with("global_")),
        "{answer}"
    );
    assert!(standard_requests(&fixture).await >= 1);
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// A workspace whose `load` calls `beacon` of the collected `demo` release.
const DEMO_FILES: [(&str, &str); 3] = [
    (
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndemo = \"=1.0.0\"\n",
    ),
    (
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\ndependencies = [\n \"demo\",\n]\n",
    ),
    ("src/lib.rs", "pub fn load() { demo::beacon(); }\n"),
];

#[tokio::test]
async fn a_package_target_gets_its_source_from_the_global_index() -> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         request_timeout = \"60s\"\nconnect_timeout = \"5s\"\n",
        fixture.endpoint
    );
    let workspace = served_workspace(&DEMO_FILES, Some(configuration)).await?;
    captured_seed(&workspace.1, "load", "src/lib.rs").await?;
    let (_directory, client, task) = workspace;
    let answer = load_answer(&client).await?;
    let row = calls_row(&answer)?;
    assert_eq!(row["symbol"], "rift://symbol/rust/demo#beacon", "{answer}");
    assert_eq!(row["path"], "src/lib.rs", "{answer}");
    assert_eq!(row["release"], "cargo/demo@1.0.0", "{answer}");
    client.cancel().await?;
    task.await?;
    Ok(())
}
