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

use global_api::rust_runtime;
use rift_protocol::{identity::SymbolAddress, query::QueryParams, revision::Revision};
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

/// The structured answer of one `symbols` read of the standard library address.
async fn standard_symbols(client: &Client) -> TestResult<Value> {
    symbols_of(client, json!({ "symbol": STD_READ })).await
}

async fn symbols_of(client: &Client, request: Value) -> TestResult<Value> {
    workspace_client::call_retrying_acceptance(
        client,
        workspace_client::tool_request("symbols", &request),
    )
    .await
}

#[tokio::test]
async fn symbols_reads_a_standard_library_address_the_project_only_uses() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let answer = standard_symbols(&client).await?;
    let sources = answer["symbols"][0]["sources"]
        .as_array()
        .ok_or_else(|| format!("sources: {answer}"))?;
    assert_eq!(sources.len(), 1, "{answer}");
    let source = sources[0]["source"].as_str().unwrap_or_default();
    assert!(
        source.contains("namespace=stdlib") && source.contains("revision=1.98.1"),
        "{answer}"
    );
    let incoming = &sources[0]["edges"]["in"]["items"];
    assert_eq!(incoming[0]["kind"], "calls", "{answer}");
    assert_eq!(
        incoming[0]["symbol"], "rift://symbol/rust/fixture#load",
        "{answer}"
    );
    assert_eq!(incoming[0]["path"], "src/lib.rs", "{answer}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn symbols_of_a_standard_library_address_with_the_global_index_off_keeps_the_library()
-> TestResult {
    let configuration = "[global]\nenabled = false\n".to_owned();
    let workspace = served_workspace(&TASK_FILES, Some(configuration)).await?;
    captured_seed(&workspace.1, "load", "src/lib.rs").await?;
    let (_directory, client, task) = workspace;
    let answer = standard_symbols(&client).await?;
    assert!(
        answer["symbols"][0]["sources"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "{answer}"
    );
    assert_eq!(answer["symbols"][0]["library"]["name"], "rust", "{answer}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn symbols_of_a_defining_address_keeps_the_callers_that_asked_another() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    // `edges` names the defining address of the use; `symbols` reads that address back.
    let (named, warnings) = load_edges(&client).await?;
    assert_eq!(named, [CORE_READ], "{warnings:?}");
    let answer = symbols_of(&client, json!({ "symbol": CORE_READ })).await?;
    let incoming = &answer["symbols"][0]["sources"][0]["edges"]["in"]["items"];
    assert_eq!(
        incoming[0]["symbol"], "rift://symbol/rust/fixture#load",
        "{answer}"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn symbols_of_a_standard_library_address_places_the_edges_in_the_release() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        edges: global_api::EdgeFixture::Library,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let answer = standard_symbols(&client).await?;
    let edges = &answer["symbols"][0]["sources"][0]["edges"];
    let rows = |direction: &str| -> Vec<(String, String, String, u64)> {
        edges[direction]["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| {
                (
                    row["kind"].as_str().unwrap_or_default().to_owned(),
                    row["symbol"].as_str().unwrap_or_default().to_owned(),
                    row["path"].as_str().unwrap_or_default().to_owned(),
                    row["line"].as_u64().unwrap_or_default(),
                )
            })
            .collect()
    };
    let row = |kind: &str, symbol: &str, path: &str, line| {
        (kind.to_owned(), symbol.to_owned(), path.to_owned(), line)
    };
    assert_eq!(
        rows("in"),
        [
            row("calls", "rift://symbol/rust/fixture#load", "src/lib.rs", 1),
            row(
                "contains",
                "rift://symbol/rust/core/fs",
                "core/src/lib.rs",
                628
            ),
        ],
        "{answer}"
    );
    assert_eq!(
        rows("out"),
        [
            row(
                "calls",
                "rift://symbol/rust/core/fs#read_to_string/inner",
                "core/src/fs.rs",
                383
            ),
            row(
                "contains",
                "rift://symbol/rust/core/fs#read_to_string/inner",
                "core/src/fs.rs",
                383
            ),
            row(
                "has_type",
                "rift://symbol/rust/core/path#Path",
                "core/src/path.rs",
                2356
            ),
        ],
        "{answer}"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn symbols_of_a_standard_library_address_keeps_the_page_asked() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let answer = symbols_of(
        &client,
        json!({ "symbol": STD_READ, "page": 2, "max_results": 1 }),
    )
    .await?;
    let entry = &answer["symbols"][0];
    assert_eq!(entry["page"], 2, "{answer}");
    assert!(
        entry["sources"].as_array().is_none_or(Vec::is_empty),
        "{answer}"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The text of one `symbols` read of the standard library address with everything included.
async fn standard_text(client: &Client) -> TestResult<String> {
    let request = json!({
        "symbol": STD_READ,
        "include": ["documentation", "edges", "preview"],
    });
    let result = client
        .call_tool(workspace_client::tool_request("symbols", &request))
        .await?;
    Ok(result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n"))
}

#[tokio::test]
async fn symbols_text_of_a_standard_library_address_has_documentation_callers_inner_and_preview()
-> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        edges: global_api::EdgeFixture::Library,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let text = standard_text(&client).await?;
    assert_eq!(
        text.trim_end(),
        "rift://symbol/rust/std/fs#read_to_string\ncontext: worktree=. (main worktree)\n\nsources (1/1):\n  rift://source?namespace=stdlib&runtime=rust&revision=1.98.1&path=core/src/fs.rs#100-200 :\n    doc: Reads the entire contents of a file into a string.\n    edges:\n      in 2/2:\n        calls    | rift://symbol/rust/fixture#load                 | src/lib.rs:1\n        contains | rift://symbol/rust/core/fs                      | core/src/lib.rs:628\n      out 3/3:\n        calls    | rift://symbol/rust/core/fs#read_to_string/inner | core/src/fs.rs:383\n        contains | rift://symbol/rust/core/fs#read_to_string/inner | core/src/fs.rs:383\n        has_type | rift://symbol/rust/core/path#Path               | core/src/path.rs:2356\n    preview:\n      pub fn read_to_string<P: AsRef<Path>>(path: P) -> io::Result<String> {\n          fn inner(path: &Path) -> io::Result<String> {\n              let mut file = File::open(path)?;"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn symbols_text_of_a_standard_library_address_with_the_global_index_off_is_the_library_answer()
-> TestResult {
    let configuration = "[global]\nenabled = false\n".to_owned();
    let workspace = served_workspace(&TASK_FILES, Some(configuration)).await?;
    captured_seed(&workspace.1, "load", "src/lib.rs").await?;
    let (_directory, client, task) = workspace;
    let text = standard_text(&client).await?;
    assert_eq!(
        text.trim_end(),
        "rift://symbol/rust/std/fs#read_to_string belongs to the standard library, rust 1.98.1.\ncontext: worktree=. (main worktree)\n\nRift does not read that library here, so it cannot check whether the symbol exists."
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The files of `TASK_FILES` with a dependency of the default registry in the lockfile; the
/// test serves another registry, so the dependency is one the global index does not serve.
const PRIVATE_FILES: [(&str, &str); 4] = [
    (
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\ninternal-lib = { version = \"0.6\", registry = \"internal\" }\n",
    ),
    (
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n\
         [[package]]\nname = \"internal-lib\"\nversion = \"0.6.1\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
    ),
    TASK_FILES[1],
    TASK_FILES[2],
];

#[tokio::test]
async fn a_standard_library_read_names_no_package_of_an_unserved_registry() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        edges: global_api::EdgeFixture::Library,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         request_timeout = \"60s\"\nconnect_timeout = \"5s\"\n\n\
         [global.registries]\ncargo = \"registry.example.test\"\n",
        fixture.endpoint
    );
    let (_directory, client, task) = served_workspace(&PRIVATE_FILES, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    let text = standard_text(&client).await?;
    assert!(text.contains("edges:"), "{text}");
    let requests = fixture.requests().await;
    let reads = requests
        .iter()
        .filter(|request| request.uri.contains("/symbols") || request.uri.contains("/edges"))
        .collect::<Vec<_>>();
    assert!(
        reads.iter().any(|request| request.uri.contains("/symbols")),
        "{requests:?}"
    );
    assert!(
        reads.iter().any(|request| request.uri.contains("/edges")),
        "{requests:?}"
    );
    for request in reads {
        let body = request
            .body
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        assert!(!body.contains("internal-lib"), "{} {body}", request.uri);
        assert!(
            !body.contains("registry.example.test"),
            "{} {body}",
            request.uri
        );
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn an_installed_package_of_an_unserved_registry_reaches_no_global_request() -> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         request_timeout = \"60s\"\nconnect_timeout = \"5s\"\n\n\
         [global.registries]\ncargo = \"registry.example.test\"\n",
        fixture.endpoint
    );
    let (_directory, client, task) = served_workspace(&DEMO_FILES, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    load_edges(&client).await?;
    for request in fixture.requests().await {
        let body = request
            .body
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        assert!(
            !body.contains("demo") && !body.contains("crates.io"),
            "{} {body}",
            request.uri
        );
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The configuration serving `registry.example.test` for cargo, so the crates.io package of
/// `PRIVATE_FILES` is one the global index does not serve.
fn unserved_configuration(fixture: &global_api::GlobalFixture) -> String {
    format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         request_timeout = \"60s\"\nconnect_timeout = \"5s\"\n\n\
         [global.registries]\ncargo = \"registry.example.test\"\n",
        fixture.endpoint
    )
}

/// Calls `tool` with `arguments`, requires an answer of the tool (a refusal of the read, not
/// of the parameters or the transport) and that no request of the fixture names the package
/// or its registry. Returns the text of the answer.
async fn assert_target_unrequested(
    client: &Client,
    fixture: &global_api::GlobalFixture,
    tool: &'static str,
    arguments: Value,
    expected: &str,
    named: &[&str],
) -> TestResult<String> {
    let result = client
        .call_tool(workspace_client::tool_request(tool, &arguments))
        .await
        .map_err(|error| format!("{tool} {arguments} failed in transport: {error}"))?;
    let answer = result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        answer.contains(expected),
        "{tool} {arguments} answered {answer}"
    );
    for request in fixture.requests().await {
        let text = format!(
            "{} {}",
            request.uri,
            request
                .body
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default()
        );
        for name in named {
            assert!(
                !text.contains(name),
                "{tool} {arguments} requested {name}: {text}"
            );
        }
    }
    Ok(answer)
}

const UNAVAILABLE: &str = "resource not found";
const PRIVATE_SYMBOL: &str = "rift://symbol/rust/internal-lib#parse";
const PRIVATE_SOURCE: &str = "rift://source?namespace=cargo&registry=crates.io&package=internal-lib&revision=0.6.1&artifact=internal-lib.crate&path=src/lib.rs";
const UNCONFIGURED_SOURCE: &str = "rift://source?namespace=maven&registry=repo.example.test&package=org.example:lib&revision=1.0.0&artifact=lib.jar&path=src/lib.rs";

#[tokio::test]
async fn symbols_of_an_unserved_registry_address_reach_no_global_request() -> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = unserved_configuration(&fixture);
    let (_directory, client, task) = served_workspace(&PRIVATE_FILES, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    for source in [PRIVATE_SOURCE, UNCONFIGURED_SOURCE] {
        assert_target_unrequested(
            &client,
            &fixture,
            "symbols",
            json!({"symbol": PRIVATE_SYMBOL, "source": source}),
            UNAVAILABLE,
            &["internal-lib", "org.example"],
        )
        .await?;
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn edges_of_an_unserved_registry_address_reach_no_global_request() -> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = unserved_configuration(&fixture);
    let (_directory, client, task) = served_workspace(&PRIVATE_FILES, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    for source in [PRIVATE_SOURCE, UNCONFIGURED_SOURCE] {
        assert_target_unrequested(
            &client,
            &fixture,
            "edges",
            json!({"symbol": PRIVATE_SYMBOL, "source": source}),
            UNAVAILABLE,
            &["internal-lib", "org.example"],
        )
        .await?;
    }
    assert_target_unrequested(
        &client,
        &fixture,
        "edges",
        json!({"symbol": PRIVATE_SYMBOL, "context": "package=pkg:cargo/internal-lib@0.6.1"}),
        UNAVAILABLE,
        &["internal-lib"],
    )
    .await?;
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn flows_with_an_unserved_registry_endpoint_reach_no_global_request() -> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = unserved_configuration(&fixture);
    let (_directory, client, task) = served_workspace(&PRIVATE_FILES, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    for source in [PRIVATE_SOURCE, UNCONFIGURED_SOURCE] {
        assert_target_unrequested(
            &client,
            &fixture,
            "flows",
            json!({
                "from": source,
                "to": "rift://symbol/rust/fixture#load"
            }),
            UNAVAILABLE,
            &["internal-lib", "org.example"],
        )
        .await?;
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_graph_walk_seeded_at_an_unserved_registry_package_reaches_no_global_request()
-> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = unserved_configuration(&fixture);
    let (_directory, client, task) = served_workspace(&PRIVATE_FILES, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    for query in [
        format!("SELECT ?to {{ <{PRIVATE_SYMBOL}> :calls ?to }}"),
        format!("SELECT ?from {{ ?from :calls <{PRIVATE_SYMBOL}> }}"),
    ] {
        assert_target_unrequested(
            &client,
            &fixture,
            "search",
            json!({"query": query}),
            UNAVAILABLE,
            &["internal-lib"],
        )
        .await?;
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The packages a lockfile pins beside the project: `greeting` at the served registry, and
/// the ones a search has to leave out.
fn python_lock(left_out: &str) -> String {
    format!(
        "version = 1\n[[package]]\nname = 'app'\nversion = '0.1.0'\nsource = {{editable = '.'}}\n\
         [[package]]\nname = 'greeting'\nversion = '1.0.0'\nsource = {{registry = 'https://pypi.org/simple'}}\n\
         {left_out}"
    )
}

#[tokio::test]
async fn a_search_of_a_project_symbol_answers_beside_a_dependency_without_one_served_release()
-> TestResult {
    let package = |version: &str, registry: &str| {
        format!(
            "[[package]]\nname = 'internal-lib'\nversion = '{version}'\nsource = {{registry = '{registry}'}}\n"
        )
    };
    let pypi = "https://pypi.org/simple";
    for (case, left_out) in [
        (
            "a private registry",
            package("0.6.1", "https://registry.private.example.test/simple"),
        ),
        (
            "two releases",
            package("0.6.1", pypi) + &package("0.7.0", pypi),
        ),
    ] {
        let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
        let configuration = format!(
            "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n",
            fixture.endpoint
        );
        let lock = python_lock(&left_out);
        let (_directory, client, task) = served_workspace(
            &[
                (
                    "pyproject.toml",
                    "[project]\nname = 'app'\nversion = '0.1.0'\n\
                     dependencies = ['greeting>=1', 'internal-lib>=0.6']\n",
                ),
                ("uv.lock", &lock),
                (
                    "app.py",
                    "def hello():\n    return 1\n\n\ndef entry():\n    return hello()\n",
                ),
            ],
            Some(configuration),
        )
        .await?;
        let seed = captured_seed(&client, "hello", "app.py").await?;
        let answered = answer(&client, &format!("SELECT ?name {{ <{seed}> :name ?name }}")).await?;
        let rows = workspace_client::query::rows(&answered)?;
        assert_eq!(rows.len(), 1, "{case}: {answered}");
        assert_eq!(
            workspace_client::query::literal(&rows[0], "name")?,
            "hello",
            "{case}: {answered}"
        );
        let asked = fixture
            .requests()
            .await
            .into_iter()
            .filter(|request| request.uri.contains("/symbols"))
            .map(|request| request.body.unwrap_or_default().to_string())
            .collect::<Vec<_>>();
        assert!(
            asked
                .iter()
                .any(|body| body.contains("pkg:pypi/greeting@1.0.0")),
            "{case}: the served dependency is asked: {asked:?}"
        );
        assert!(
            asked
                .iter()
                .all(|body| !body.contains("pkg:pypi/internal-lib")),
            "{case}: {asked:?}"
        );
        client.cancel().await?;
        task.await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_request_for_a_served_dependency_fails_the_search() -> TestResult {
    let configuration =
        "[global]\nenabled = true\nendpoint = \"http://127.0.0.1:1/rift\"\nattempts = 1\n"
            .to_owned();
    let lock = python_lock("");
    let (_directory, client, task) = served_workspace(
        &[
            (
                "pyproject.toml",
                "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['greeting>=1']\n",
            ),
            ("uv.lock", &lock),
            ("app.py", "def hello():\n    return 1\n"),
        ],
        Some(configuration),
    )
    .await?;
    let query = "SELECT ?name { <rift://symbol/python/app#hello> :name ?name }";
    let result = client
        .call_tool(workspace_client::tool_request(
            "search",
            &json!({"query": query}),
        ))
        .await?;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

const STD_SOURCE: &str =
    "rift://source?namespace=stdlib&runtime=rust&revision=1.98.1&path=core/src/fs.rs#100-200";

/// The lockfiles that record `internal-lib` in ways the global index must not be asked about.
fn private_lockfiles() -> Vec<(&'static str, String)> {
    let package = |version: &str, source: &str| {
        format!(
            "[[package]]\nname = \"internal-lib\"\nversion = \"{version}\"\nsource = \"{source}\"\n\n"
        )
    };
    let head = "version = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n";
    let crates = "registry+https://github.com/rust-lang/crates.io-index";
    let private = "registry+https://registry.private.example.test/index";
    vec![
        (
            "several versions",
            format!(
                "{head}{}{}",
                package("0.6.1", crates),
                package("0.7.0", crates)
            ),
        ),
        (
            "several registries",
            format!(
                "{head}{}{}",
                package("0.6.1", crates),
                package("0.6.1", private)
            ),
        ),
        (
            "a private registry entry",
            format!("{head}{}", package("0.6.1", private)),
        ),
    ]
}

#[tokio::test]
async fn no_request_names_a_private_package_whatever_the_dependency_context_records() -> TestResult
{
    for (case, lock) in private_lockfiles() {
        let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
        let configuration = unserved_configuration(&fixture);
        let files: [(&str, &str); 4] = [
            PRIVATE_FILES[0],
            ("Cargo.lock", &lock),
            PRIVATE_FILES[2],
            PRIVATE_FILES[3],
        ];
        let (_directory, client, task) = served_workspace(&files, Some(configuration)).await?;
        captured_seed(&client, "load", "src/lib.rs").await?;
        for (tool, arguments) in [
            ("symbols", json!({"symbol": PRIVATE_SYMBOL})),
            ("edges", json!({"symbol": PRIVATE_SYMBOL})),
            (
                "edges",
                json!({"symbol": PRIVATE_SYMBOL, "context": "package=pkg:cargo/internal-lib@0.6.1"}),
            ),
            (
                "edges",
                json!({"symbol": PRIVATE_SYMBOL, "context": "package=pkg:cargo/internal-lib@9.9.9"}),
            ),
            ("flows", json!({"from": STD_SOURCE, "to": PRIVATE_SYMBOL})),
            ("flows", json!({"from": PRIVATE_SYMBOL, "to": STD_SOURCE})),
        ] {
            assert_target_unrequested(
                &client,
                &fixture,
                tool,
                arguments,
                "",
                &["internal-lib", "internal_lib"],
            )
            .await
            .map_err(|error| format!("{case}: {error}"))?;
        }
        client.cancel().await?;
        task.await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_served_runtime_source_and_a_private_symbol_reach_no_global_request() -> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = unserved_configuration(&fixture);
    let (_directory, client, task) = served_workspace(&PRIVATE_FILES, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    for (from, to) in [(STD_SOURCE, PRIVATE_SYMBOL), (PRIVATE_SYMBOL, STD_SOURCE)] {
        assert_target_unrequested(
            &client,
            &fixture,
            "flows",
            json!({"from": from, "to": to}),
            UNAVAILABLE,
            &["internal-lib"],
        )
        .await?;
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The structured answer of one `flows` read from `load` to `to`.
async fn load_flows(client: &Client, to: &str) -> TestResult<Value> {
    load_flows_page(client, to, 1).await
}

/// One page of the `flows` read from `load` to `to`, one flow per page.
async fn load_flows_page(client: &Client, to: &str, page: u32) -> TestResult<Value> {
    let request = json!({
        "from": "rift://symbol/rust/fixture#load",
        "to": to,
        "page": page,
        "max_results": 1
    });
    workspace_client::call_retrying_acceptance(
        client,
        workspace_client::tool_request("flows", &request),
    )
    .await
}

#[tokio::test]
async fn flows_take_an_accepted_standard_library_target_as_the_last_hop() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let answer = load_flows(&client, CORE_READ).await?;
    let flows = answer["flows"]
        .as_array()
        .ok_or_else(|| format!("flows: {answer}"))?;
    assert_eq!(flows.len(), 1, "{answer}");
    let steps = flows[0]["steps"]
        .as_array()
        .ok_or_else(|| format!("steps: {answer}"))?;
    let symbols = steps
        .iter()
        .map(|step| step["symbol"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        symbols,
        [Some("rift://symbol/rust/fixture#load"), Some(CORE_READ)],
        "{answer}"
    );
    assert_eq!(steps[1]["kind"], "calls", "{answer}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_page_past_the_last_flow_into_the_standard_library_is_empty() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let answer = load_flows_page(&client, CORE_READ, 2).await?;
    assert_eq!(answer["flows"], json!([]), "{answer}");
    assert_eq!(answer["page"], 2, "{answer}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn with_the_global_index_off_flows_find_no_flow_into_the_standard_library() -> TestResult {
    let workspace =
        served_workspace(&TASK_FILES, Some("[global]\nenabled = false\n".to_owned())).await?;
    captured_seed(&workspace.1, "load", "src/lib.rs").await?;
    let (_directory, client, task) = workspace;
    let request = json!({"from": "rift://symbol/rust/fixture#load", "to": STD_READ});
    let outcome = client
        .call_tool(workspace_client::tool_request("flows", &request))
        .await;
    assert!(
        outcome.map_or(true, |result| result.is_error == Some(true)),
        "no flow is found"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

async fn computed_answer(
    fixture: &global_api::GlobalFixture,
    endpoint: &str,
    body: Value,
) -> TestResult<Value> {
    let response = reqwest::Client::new()
        .post(format!("{}/{endpoint}", fixture.endpoint))
        .json(&body)
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::OK, "{endpoint}");
    Ok(response.json().await?)
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one answer read through three endpoints"
)]
async fn the_fake_answers_read_to_string_from_the_computed_slice() -> TestResult {
    const RELEASE: &str = "pkg:stdlib/rust@1.98.1";
    const READ: &str = "rift://symbol/rust/std/fs#read_to_string";
    const PATH: &str = "rift://symbol/rust/std/path#Path";
    const RESULT: &str = "rift://symbol/rust/core/result#Result";
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        computed_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let symbols = computed_answer(
        &fixture,
        "symbols",
        json!({"revision": RELEASE, "fqdn": [READ, PATH, RESULT], "max_results": 10}),
    )
    .await?;
    assert_eq!(symbols["revision"], RELEASE, "{symbols}");
    let places = symbols["symbols"]
        .as_array()
        .ok_or("symbols")?
        .iter()
        .map(|symbol| {
            let source = &symbol["candidates"][0]["sources"][0];
            (
                symbol["fqdn"].as_str().unwrap_or_default().to_owned(),
                source["uri"].as_str().unwrap_or_default().to_owned(),
                source["line"].as_u64(),
            )
        })
        .collect::<Vec<_>>();
    let uri = |path: &str, range: &str| {
        format!("rift://source?namespace=stdlib&runtime=rust&revision=1.98.1&path={path}#{range}")
    };
    assert_eq!(
        places[0],
        (
            READ.to_owned(),
            uri("std/src/fs.rs", "14024-14496"),
            Some(382)
        )
    );
    assert_eq!(places[1].2, Some(2356), "{symbols}");
    assert!(places[1].1.contains("path=std/src/path.rs"), "{symbols}");
    assert_eq!(places[2].2, Some(557), "{symbols}");
    assert!(places[2].1.contains("path=core/src/result.rs"), "{symbols}");
    let unknown = computed_answer(
        &fixture,
        "symbols",
        json!({"revision": RELEASE, "fqdn": "rift://symbol/rust/std/io#Result"}),
    )
    .await?;
    assert_eq!(unknown["symbols"][0]["candidates"], json!([]), "{unknown}");

    let module = computed_answer(
        &fixture,
        "symbols",
        json!({"revision": RELEASE, "fqdn": "rift://symbol/rust/std/fs"}),
    )
    .await?;
    let module_source = &module["symbols"][0]["candidates"][0]["sources"][0];
    assert_eq!(module_source["line"], 628, "{module}");

    let edges = computed_answer(
        &fixture,
        "edges",
        json!({"revision": RELEASE, "fqdn": READ, "max_results": 10}),
    )
    .await?;
    let candidate = &edges["symbols"][0]["candidates"][0];
    assert_eq!(
        candidate["sources"][0], symbols["symbols"][0]["candidates"][0]["sources"][0]["uri"],
        "{edges}"
    );
    let listed = candidate["edges"].as_array().ok_or("edges")?;
    let rows = |incoming: bool| {
        listed
            .iter()
            .filter(|edge| edge.get("from_symbol").is_some() == incoming)
            .map(|edge| {
                (
                    edge["kind"].as_str().unwrap_or_default(),
                    edge["from_symbol"]
                        .as_str()
                        .or(edge["to"].as_str())
                        .unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        rows(true),
        [("contains", "rift://symbol/rust/std/fs")],
        "{edges}"
    );
    assert_eq!(
        rows(false),
        [
            ("calls", "rift://symbol/rust/std/fs#read_to_string/inner"),
            ("contains", "rift://symbol/rust/std/fs#read_to_string/inner"),
            ("has_type", PATH),
        ],
        "{edges}"
    );
    let incoming = listed
        .iter()
        .find(|edge| edge.get("from_symbol").is_some())
        .ok_or("incoming edge")?;
    assert_eq!(incoming["from"], module_source["uri"], "{edges}");
    assert_eq!(
        incoming["entries"][0]["target_source"],
        candidate["sources"][0]
    );
    let path = listed
        .iter()
        .find(|edge| edge["to"] == PATH)
        .ok_or("has_type edge")?;
    assert_eq!(
        path["entries"][0]["target_source"],
        symbols["symbols"][1]["candidates"][0]["sources"][0]["uri"],
        "{edges}"
    );

    let source =
        computed_answer(&fixture, "sources", json!({"uri": candidate["sources"][0]})).await?;
    let text = source["contents"][0]["text"]
        .as_str()
        .ok_or("source text")?;
    assert!(
        text.starts_with("pub fn read_to_string<P: AsRef<Path>>(path: P) -> io::Result<String> {"),
        "{source}"
    );
    Ok(())
}

#[test]
fn the_slice_publishes_std_and_core_at_the_release() {
    let (library, release) = rust_runtime::toolchain();
    let publication = rust_runtime::publication(&library, &release);
    assert_eq!(publication.units.len(), rust_runtime::FILES.len());
    for file in rust_runtime::FILES {
        let unit = publication
            .units
            .iter()
            .find(|unit| unit.path.0 == file)
            .unwrap_or_else(|| panic!("{file} has no source unit"));
        assert!(unit.source_complete, "{file} source is complete");
    }
    assert_eq!(
        publication.revision,
        Revision::release(&rust_runtime::namespace(), rust_runtime::VERSION)
            .expect("Rust release revision")
    );
    let primary = rust_runtime::primary_declarations(&publication);
    let declared = |address: &str| {
        let address = SymbolAddress::parse(address).expect("standard library address");
        let declaration = primary
            .get(&address)
            .unwrap_or_else(|| panic!("{address} has no declaration"));
        (
            declaration.unit.to_string(),
            declaration.line,
            declaration.syntax_element_kind.clone().unwrap_or_default(),
        )
    };
    let unit = |path: &str| format!("rift://source?namespace=stdlib&runtime=rust&path={path}");
    for (address, path, line, kind) in [
        (
            "rift://symbol/rust/std/fs",
            "std/src/lib.rs",
            628,
            "mod_item",
        ),
        (
            "rift://symbol/rust/std/fs#read_to_string",
            "std/src/fs.rs",
            382,
            "function_item",
        ),
        (
            "rift://symbol/rust/std/fs#read_to_string/inner",
            "std/src/fs.rs",
            383,
            "function_item",
        ),
        (
            "rift://symbol/rust/std/path#Path",
            "std/src/path.rs",
            2356,
            "struct_item",
        ),
        (
            "rift://symbol/rust/core/result#Result",
            "core/src/result.rs",
            557,
            "enum_item",
        ),
    ] {
        assert_eq!(
            declared(address),
            (unit(path), line, kind.to_owned()),
            "{address}"
        );
    }
    let read_to_string = SymbolAddress::parse("rift://symbol/rust/std/fs#read_to_string")
        .expect("standard library address");
    let range = &primary[&read_to_string].range;
    assert_eq!((range.start, range.end), (14024, 14496));
}

#[test]
fn the_slice_publication_bytes_are_identical_across_runs() {
    let (library, release) = rust_runtime::toolchain();
    let analyze = || {
        serde_json::to_vec(&rust_runtime::publication(&library, &release))
            .expect("Rust standard library publication bytes")
    };
    let first = analyze();
    let second = analyze();
    assert!(
        first == second,
        "Rust standard library publication bytes differ"
    );
}
