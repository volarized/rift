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
mod settled_edges;

use std::collections::BTreeSet;

use global_api::rust_runtime;
use rift_protocol::{identity::SymbolAddress, query::QueryParams, revision::Revision};
use serde_json::{Value, json};
use settled_edges::{awaits_global_answer, settled_edges};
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
             pub fn build() { let built: Vec<u8> = Vec::new(); }\n pub fn written() { let other = std::vec::Vec::<u8>::new(); }\n pub fn explicit() { let other = std::prelude::v1::Vec::<u8>::new(); }\n",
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
            "fixture#written",
            "calls",
            "rift://symbol/rust/alloc/vec#Vec/new",
        ),
        (
            "fixture#explicit",
            "calls",
            "rift://symbol/rust/alloc/vec#Vec/new",
        ),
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
    for from in ["<rift://symbol/python/app#encode>", "?caller"] {
        let joined = answer(
            &client,
            &format!("SELECT DISTINCT ?name {{ {from} :calls ?target . ?target :name ?name }}"),
        )
        .await?;
        let names = workspace_client::query::rows(&joined)?
            .iter()
            .map(|row| workspace_client::query::literal(row, "name"))
            .collect::<Result<BTreeSet<_>, _>>()?;
        assert_eq!(names, BTreeSet::from(["greet", "join", "len"]));
    }
    for name in ["greet", "len"] {
        let callers = answer(
            &client,
            &format!(
                "SELECT DISTINCT ?caller {{ ?caller :calls ?target . ?target :name '{name}' }}"
            ),
        )
        .await?;
        let matched = workspace_client::query::rows(&callers)?;
        assert_eq!(matched.len(), 1, "{callers}");
        assert_eq!(
            workspace_client::query::iri(&matched[0], "caller")?,
            "rift://symbol/python/app#encode"
        );
    }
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
    let zod = "rift://symbol/javascript/zod";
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

/// Requires `run` in `path` to call the project's `helper`, declared at `line` of the same file,
/// and `library`. The edge to `helper` names its place, and a walk that asks for names answers
/// with the project's symbols: `helper` from `run`, and `run` back from `library`.
async fn assert_named_callees(
    files: &[(&str, &str)],
    path: &str,
    line: u64,
    library: &str,
) -> TestResult {
    let (_directory, client, task) = served_workspace(files, None).await?;
    let run = captured_seed(&client, "run", path).await?;
    let helper = captured_seed(&client, "helper", path).await?;
    assert_edges(&client, &run, "calls", &[&helper, library]).await?;
    let request = json!({ "symbol": run, "direction": "out" });
    let edges = workspace_client::call_retrying_acceptance(
        &client,
        workspace_client::tool_request("edges", &request),
    )
    .await?;
    let items = edges["symbols"][0]["edges"]["out"]["items"].as_array();
    let row = items
        .and_then(|items| items.iter().find(|item| item["symbol"] == helper))
        .ok_or("the edge to helper")?;
    assert_eq!(row["path"], path, "{edges}");
    assert_eq!(row["line"], line, "{edges}");
    let from_run = format!("<{run}> :calls ?symbol");
    let to_library = format!("?symbol :calls <{library}>");
    let library_name = library.rsplit('#').next().ok_or("library member")?;
    for (walk, expected) in [
        (from_run, vec!["helper", library_name]),
        (to_library, vec!["run"]),
    ] {
        let query = format!("SELECT ?name {{ {walk} . ?symbol :name ?name }}");
        let response = answer(&client, &query).await?;
        let rows = workspace_client::query::rows(&response)?;
        assert_eq!(rows.len(), expected.len(), "{query}: {response}");
        let names = rows
            .iter()
            .map(|row| workspace_client::query::literal(row, "name"))
            .collect::<Result<BTreeSet<_>, _>>()?;
        assert_eq!(names, expected.into_iter().collect(), "{query}: {response}");
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_python_walk_names_its_project_callees_beside_a_broken_file() -> TestResult {
    let main = "import os\n\ndef helper():\n    pass\n\n\
                def run():\n    helper()\n    os.path.join('a', 'b')\n";
    let broken = "def valid():\n    pass\ndef broken(: pass\n";
    let files = [("broken.py", broken), ("main.py", main)];
    assert_named_callees(&files, "main.py", 3, "rift://symbol/python/os/path#join").await
}

#[tokio::test]
async fn a_typescript_walk_names_its_project_callees_beside_a_broken_file() -> TestResult {
    let files = [
        (
            "package.json",
            "{\"name\":\"app\",\"version\":\"1.0.0\",\"dependencies\":{\"zod\":\"4.6.7\"}}",
        ),
        (
            "src/broken.ts",
            "export function stray() {}\n\
             export const broken = { value: (globalThis as any)?.value ?? }\n",
        ),
        (
            "src/app.ts",
            "import { parse } from \"zod\";\nexport function helper() {}\n\
             export function run() { helper(); parse(1); }\n",
        ),
    ];
    let library = "rift://symbol/javascript/zod#parse";
    assert_named_callees(&files, "src/app.ts", 2, library).await
}

#[tokio::test]
async fn a_rust_walk_names_its_project_callees_beside_a_broken_file() -> TestResult {
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("stray/broken.rs", "pub fn broken( {}\n"),
        (
            "src/lib.rs",
            "pub fn helper() {}\n\
             pub fn run() { helper(); let _ = std::fs::read_to_string(\"a\"); }\n",
        ),
    ];
    assert_named_callees(&files, "src/lib.rs", 1, STD_READ).await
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

/// The `calls` symbols and the warnings of the `edges` of `load`, once the global index has
/// answered.
async fn load_edges(client: &Client) -> TestResult<(Vec<String>, Vec<Value>)> {
    let request = json!({
        "symbol": "rift://symbol/rust/fixture#load",
        "direction": "out",
    });
    let (answer, warnings) =
        workspace_client::ReadDiagnostics::observe(settled_edges(client, &request)).await?;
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
         timeouts.request = \"60s\"\ntimeouts.connect = \"5s\"\n",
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
async fn every_symbol_of_one_edges_read_gets_its_standard_library_targets() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n",
        fixture.endpoint
    );
    let source = "pub fn idle() {}\npub fn load() { let _ = std::fs::read_to_string(\"a\"); }\n\
                  pub fn list() { let _ = std::fs::read_dir(\"a\"); }\n";
    let files = [TASK_FILES[0], TASK_FILES[1], ("src/lib.rs", source)];
    let (_directory, client, task) = served_workspace(&files, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    let names = ["idle", "load", "list"].map(|name| format!("rift://symbol/rust/fixture#{name}"));
    let request = json!({"symbol": names, "direction": "out"});
    let answer = settled_edges(&client, &request).await?;
    for (index, called) in [(1, "read_to_string"), (2, "read_dir")] {
        let row = answer["symbols"][index]["edges"]["out"]["items"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["kind"] == "calls"))
            .ok_or_else(|| format!("a calls row of symbol {index}: {answer}"))?;
        assert_eq!(
            row["symbol"],
            format!("rift://symbol/rust/core/fs#{called}"),
            "{answer}"
        );
        assert_eq!(row["path"], "core/src/fs.rs", "{answer}");
        assert_eq!(row["release"], "stdlib/rust@1.98.1", "{answer}");
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The first answer of `edges` for `arguments`, whatever the global index did meanwhile.
async fn first_edges(client: &Client, arguments: &Value) -> TestResult<Value> {
    workspace_client::call_retrying_acceptance(
        client,
        workspace_client::tool_request("edges", arguments),
    )
    .await
}

/// The request for every edge that leaves `load`.
fn edges_of_load() -> Value {
    json!({"symbol": "rift://symbol/rust/fixture#load", "direction": "out"})
}

/// A service that answers the standard library, once the test releases its answers.
async fn held_library() -> TestResult<global_api::GlobalFixture> {
    Ok(
        global_api::GlobalFixture::start_with(global_api::FixtureOptions {
            rust_standard_library: true,
            hold: Some(global_api::Hold::UntilRelease),
            ..global_api::FixtureOptions::default()
        })
        .await?,
    )
}

#[tokio::test]
async fn a_held_answer_leaves_the_row_as_written_and_the_next_read_has_file_and_release()
-> TestResult {
    let fixture = held_library().await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let first = first_edges(&client, &edges_of_load()).await?;
    let row = calls_row(&first)?;
    assert_eq!(row["symbol"], STD_READ, "{first}");
    assert!(
        row.get("path").is_none() && row.get("release").is_none(),
        "{first}"
    );
    assert_eq!(
        first["warnings"],
        json!([{"code": "global_answer_pending", "targets": 1}]),
        "{first}"
    );
    fixture.release();
    let later = load_answer(&client).await?;
    let row = calls_row(&later)?;
    assert_eq!(row["symbol"], CORE_READ, "{later}");
    assert_eq!(row["path"], "core/src/fs.rs", "{later}");
    assert_eq!(row["release"], "stdlib/rust@1.98.1", "{later}");
    assert!(later.get("warnings").is_none(), "{later}");
    assert_eq!(
        standard_requests(&fixture).await,
        1,
        "the request of the first read goes on after it, and no later read repeats it"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn questions_at_the_same_time_send_one_request_for_one_name() -> TestResult {
    let fixture = held_library().await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let load = "rift://symbol/rust/fixture#load";
    let edges = edges_of_load();
    let (first, second) = futures_util::future::try_join(
        first_edges(&client, &edges),
        symbols_of(&client, json!({ "symbol": load })),
    )
    .await?;
    assert_eq!(calls_row(&first)?["symbol"], STD_READ, "{first}");
    let rows = &second["symbols"][0]["sources"][0]["edges"]["out"]["items"];
    assert_eq!(rows[0]["symbol"], STD_READ, "{second}");
    fixture.release();
    load_answer(&client).await?;
    assert_eq!(standard_requests(&fixture).await, 1);
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The library functions the project of `MANY_FILES` calls, each from a function of its own
/// and all from `all`.
const MANY_CALLED: [&str; 6] = ["copy", "read", "read_dir", "remove_file", "rename", "write"];

/// The files of `TASK_FILES` whose `all` calls two functions of the project and every one of
/// `MANY_CALLED`, and whose `both` calls one library function by two spellings.
fn many_files() -> Vec<(&'static str, String)> {
    let calls = MANY_CALLED.map(|name| format!("std::fs::{name}();"));
    let mut source = format!(
        "pub fn zeta() {{}}\npub fn alpha() {{}}\npub fn all() {{ zeta(); alpha(); {} }}\n",
        calls.join(" ")
    );
    let callers = MANY_CALLED.map(|name| format!("pub fn use_{name}() {{ std::fs::{name}(); }}\n"));
    source.push_str(&callers.concat());
    source.push_str(
        "pub fn both() { std::mem::swap(); zeta(); std::fs::read(); core::mem::swap(); alpha(); }\n",
    );
    vec![
        (TASK_FILES[0].0, TASK_FILES[0].1.to_owned()),
        (TASK_FILES[1].0, TASK_FILES[1].1.to_owned()),
        ("src/lib.rs", source),
    ]
}

/// Serves `many_files` with the `[global]` table `global`.
async fn served_many(
    global: &str,
) -> TestResult<(tempfile::TempDir, Client, tokio::task::JoinHandle<()>)> {
    let files = many_files();
    let files = files
        .iter()
        .map(|(path, text)| (*path, text.as_str()))
        .collect::<Vec<_>>();
    let workspace = served_workspace(&files, Some(global.to_owned())).await?;
    captured_seed(&workspace.1, "all", "src/lib.rs").await?;
    Ok(workspace)
}

/// The `[global]` table of a service at `endpoint` with the limits a server has by default.
fn default_limits(endpoint: &str) -> String {
    format!("[global]\nenabled = true\nendpoint = \"{endpoint}\"\n")
}

/// The longest a read about the project may take in these tests. A read that waits for the
/// global index until its deadline takes about nine seconds.
const PROJECT_READ_MAX: std::time::Duration = std::time::Duration::from_secs(5);

/// The outgoing rows `edges` lists: kind, symbol, file and the places the project writes them.
fn written_rows(answer: &Value) -> TestResult<Vec<Value>> {
    let items = answer["symbols"][0]["edges"]["out"]["items"]
        .as_array()
        .ok_or_else(|| format!("outgoing edges: {answer}"))?;
    Ok(items
        .iter()
        .map(|item| json!([item["kind"], item["symbol"], item["path"], item["at"]]))
        .collect())
}

/// A service that is off, slow, silent, failing or empty changes no edge of the project, and a
/// read does not wait for it until its deadline.
#[tokio::test]
async fn every_state_of_the_global_index_leaves_the_same_edges_in_time() -> TestResult {
    use global_api::{FixtureOptions, Hold};
    let request = json!({"symbol": "rift://symbol/rust/fixture#all", "direction": "out"});
    let (_directory, client, task) = served_many("[global]\nenabled = false\n").await?;
    let off = first_edges(&client, &request).await?;
    client.cancel().await?;
    task.await?;
    let written = written_rows(&off)?;
    for name in MANY_CALLED {
        let symbol = format!("rift://symbol/rust/std/fs#{name}");
        assert!(written.iter().any(|row| row[1] == symbol), "{name}: {off}");
    }
    let standard = FixtureOptions {
        rust_standard_library: true,
        ..FixtureOptions::default()
    };
    let slow = Hold::Capabilities(std::time::Duration::from_secs(3));
    for (state, options) in [
        (
            "slow",
            FixtureOptions {
                hold: Some(slow),
                ..standard
            },
        ),
        (
            "silent",
            FixtureOptions {
                hold: Some(Hold::UntilRelease),
                ..standard
            },
        ),
        (
            "failing",
            FixtureOptions {
                problem: Some(axum::http::StatusCode::SERVICE_UNAVAILABLE),
                ..standard
            },
        ),
        (
            "empty",
            FixtureOptions {
                empty: true,
                ..standard
            },
        ),
    ] {
        let fixture = global_api::GlobalFixture::start_with(options).await?;
        let (_directory, client, task) = served_many(&default_limits(&fixture.endpoint)).await?;
        let started = tokio::time::Instant::now();
        let answer = first_edges(&client, &request).await?;
        let elapsed = started.elapsed();
        assert!(elapsed < PROJECT_READ_MAX, "{state}: {elapsed:?}");
        assert_eq!(written_rows(&answer)?, written, "{state}: {answer}");
        client.cancel().await?;
        task.await?;
    }
    Ok(())
}

/// `symbols` of several addresses reads the edges of each source on its own. A silent service
/// delays the whole answer once, and the next answer has every file.
#[tokio::test]
async fn symbols_of_several_sources_wait_once_and_name_every_file_later() -> TestResult {
    let fixture = held_library().await?;
    let (_directory, client, task) = served_many(&default_limits(&fixture.endpoint)).await?;
    let names = MANY_CALLED.map(|name| format!("rift://symbol/rust/fixture#use_{name}"));
    let request = json!({ "symbol": names });
    let started = tokio::time::Instant::now();
    let first = symbols_of(&client, request.clone()).await?;
    let elapsed = started.elapsed();
    assert!(elapsed < PROJECT_READ_MAX, "{elapsed:?}");
    let called = |answer: &Value, index: usize| {
        let edges = &answer["symbols"][index]["sources"][0]["edges"]["out"];
        edges["items"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["kind"] == "calls"))
            .cloned()
            .ok_or_else(|| format!("a calls row of symbol {index}: {answer}"))
    };
    for (index, name) in MANY_CALLED.iter().enumerate() {
        let row = called(&first, index)?;
        assert_eq!(
            row["symbol"],
            format!("rift://symbol/rust/std/fs#{name}"),
            "{first}"
        );
        assert!(row.get("path").is_none(), "{first}");
    }
    assert!(
        first.get("warnings").is_none(),
        "the log alone says what an answer of `symbols` went without: {first}"
    );
    fixture.release();
    let all = json!({"symbol": "rift://symbol/rust/fixture#all", "direction": "out"});
    settled_edges(&client, &all).await?;
    let asked = standard_requests(&fixture).await;
    let later = symbols_of(&client, request).await?;
    for (index, name) in MANY_CALLED.iter().enumerate() {
        let row = called(&later, index)?;
        assert_eq!(
            row["symbol"],
            format!("rift://symbol/rust/core/fs#{name}"),
            "{later}"
        );
        assert_eq!(row["path"], "core/src/fs.rs", "{later}");
    }
    assert_eq!(standard_requests(&fixture).await, asked, "{later}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The rows of every page of `request` from `page` on, each as its kind, the name of its
/// symbol and the first place the project writes it.
async fn rows_from_page(client: &Client, request: &Value, page: u64) -> TestResult<Vec<String>> {
    let mut rows = Vec::new();
    let mut next = page;
    loop {
        let mut request = request.clone();
        request["page"] = json!(next);
        let answer = first_edges(client, &request).await?;
        let entry = &answer["symbols"][0];
        for item in entry["edges"]["out"]["items"].as_array().ok_or("items")? {
            let symbol = item["symbol"].as_str().ok_or("symbol")?;
            let name = symbol.rsplit('#').next().unwrap_or(symbol);
            rows.push(format!(
                "{} {name} {}",
                item["kind"], item["at"][0]["source"]
            ));
        }
        if next >= entry["pages"].as_u64().ok_or("pages")? {
            return Ok(rows);
        }
        next += 1;
    }
}

/// The order of the rows comes from the project. Names that arrive between two pages move and
/// double no row, also when two spellings of a function mean one declaration.
#[tokio::test]
async fn an_answer_between_two_pages_moves_and_doubles_no_row() -> TestResult {
    let fixture = held_library().await?;
    let (_directory, client, task) = served_many(&default_limits(&fixture.endpoint)).await?;
    let mut begun = Vec::new();
    for name in ["both", "all"] {
        let symbol = format!("rift://symbol/rust/fixture#{name}");
        let whole = json!({"symbol": symbol, "direction": "out", "max_results": 100});
        let paged = json!({"symbol": symbol, "direction": "out", "max_results": 3});
        let expected = rows_from_page(&client, &whole, 1).await?;
        let first = first_edges(&client, &paged).await?;
        assert!(awaits_global_answer(&first), "{first}");
        begun.push((whole, paged, expected, first));
    }
    fixture.release();
    let mut answers = Vec::new();
    for (whole, paged, expected, first) in begun {
        let settled = settled_edges(&client, &whole).await?;
        let page = &first["symbols"][0]["edges"]["out"];
        assert_eq!(
            settled["symbols"][0]["edges"]["out"]["total"],
            page["total"]
        );
        assert_eq!(page["items"].as_array().map(Vec::len), Some(3), "{first}");
        let later = rows_from_page(&client, &paged, 2).await?;
        assert_eq!(later, expected[3..], "page 1: {first}");
        assert_eq!(rows_from_page(&client, &paged, 1).await?, expected);
        answers.push(settled);
    }
    let both = &answers[0];
    let swaps = both["symbols"][0]["edges"]["out"]["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .filter(|item| {
            item["kind"] == "calls" && item["symbol"] == "rift://symbol/rust/core/mem#swap"
        })
        .collect::<Vec<_>>();
    assert_eq!(swaps.len(), 2, "each spelling has its row: {both}");
    assert_ne!(swaps[0]["at"], swaps[1]["at"], "{both}");
    assert!(swaps.iter().all(|row| row["path"].is_string()), "{both}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// A package symbol without its file is in the warning too, not only one of the standard
/// library.
#[tokio::test]
async fn a_package_name_the_index_has_not_answered_is_in_the_warning() -> TestResult {
    let fixture = global_api::GlobalFixture::start_holding(
        global_api::SymbolFixture::Valid,
        Some(global_api::Hold::UntilRelease),
    )
    .await?;
    let lock = python_lock("");
    let files = [
        (
            "pyproject.toml",
            "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['greeting>=1']\n",
        ),
        ("uv.lock", lock.as_str()),
        (
            "app.py",
            "from greeting import greet\n\n\ndef hello():\n    greet('a')\n",
        ),
    ];
    let configuration = default_limits(&fixture.endpoint);
    let (_directory, client, task) = served_workspace(&files, Some(configuration)).await?;
    captured_seed(&client, "hello", "app.py").await?;
    let request = json!({"symbol": "rift://symbol/python/app#hello", "direction": "out"});
    let first = first_edges(&client, &request).await?;
    let row = calls_row(&first)?;
    assert_eq!(
        row["symbol"], "rift://symbol/python/greeting#greet",
        "{first}"
    );
    assert_eq!(
        first["warnings"],
        json!([{"code": "global_answer_pending", "targets": 1}]),
        "{first}"
    );
    fixture.release();
    let later = settled_edges(&client, &request).await?;
    assert!(later.get("warnings").is_none(), "{later}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// `search` waits for library names until its deadline, and keeps the names as written then.
#[tokio::test]
async fn a_search_keeps_the_written_name_when_its_deadline_ends_the_wait() -> TestResult {
    let hold = std::time::Duration::from_secs(30);
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        hold: Some(global_api::Hold::Read(hold)),
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) =
        served_task(&fixture, "[server]\ntimeouts.index = \"4s\"\n\n").await?;
    let started = tokio::time::Instant::now();
    let query = "SELECT ?to { <rift://symbol/rust/fixture#load> :calls ?to }";
    let (found, warnings) = answer_with_warnings(&client, query).await?;
    assert!(started.elapsed() < hold, "the read deadline ends the wait");
    assert_eq!(targets(&found)?, BTreeSet::from([STD_READ.to_owned()]));
    assert!(warns_of(&warnings, "calls"), "{warnings:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// A question the service did not answer in its time costs the next ones no wait: the failure
/// is remembered, and no request is sent for it again.
#[tokio::test]
async fn a_silent_global_index_is_asked_once_until_the_failure_lifetime_ends() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        hold: Some(global_api::Hold::Read(std::time::Duration::from_mins(1))),
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"1s\"\ntimeouts.connect = \"500ms\"\nfailure_ttl = \"10m\"\n",
        fixture.endpoint
    );
    let (_directory, client, task) = served_workspace(&TASK_FILES, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    let first = first_edges(&client, &edges_of_load()).await?;
    assert_eq!(calls_row(&first)?["symbol"], STD_READ, "{first}");
    assert!(
        awaits_global_answer(&first),
        "the first read ends before the request does: {first}"
    );
    for _ in 0..2 {
        let answer = load_answer(&client).await?;
        assert_eq!(calls_row(&answer)?["symbol"], STD_READ, "{answer}");
        let warning = &answer["warnings"][0];
        assert_eq!(warning["code"], "global_api_unavailable", "{answer}");
        assert_eq!(warning["targets"], 1, "{answer}");
    }
    assert_eq!(standard_requests(&fixture).await, 1);
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The structured answer of the `edges` of `load`, once the global index has answered.
async fn load_answer(client: &Client) -> TestResult<Value> {
    let request = json!({
        "symbol": "rift://symbol/rust/fixture#load",
        "direction": "out",
    });
    settled_edges(client, &request).await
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
         attempts = 1\ntimeouts.request = \"5s\"\ntimeouts.connect = \"1s\"\n"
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
    let query = format!("SELECT ?from {{ ?from :calls <{STD_READ}> }}");
    let callers = self::answer(&client, &query).await?;
    let rows = workspace_client::query::rows(&callers)?;
    assert_eq!(rows.len(), 1, "{callers}");
    assert_eq!(
        workspace_client::query::iri(&rows[0], "from")?,
        "rift://symbol/rust/fixture#load",
        "{callers}"
    );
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
         timeouts.request = \"60s\"\ntimeouts.connect = \"5s\"\n",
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

/// Answers each of `queries` over a `load` that calls `helper` of the project and `beacon` of a
/// package without an installed source, whose edges the global index does not offer.
async fn answers_past_unoffered_edges(queries: &[&str]) -> TestResult<Vec<Value>> {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        edges: global_api::EdgeFixture::Unavailable,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"60s\"\ntimeouts.connect = \"5s\"\n",
        fixture.endpoint
    );
    let [manifest, lock, _] = DEMO_FILES;
    let source = "pub fn load() { helper(); demo::beacon(); }\npub fn helper() {}\n";
    let files = [manifest, lock, ("src/lib.rs", source)];
    let (_directory, client, task) = served_workspace(&files, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    let mut answers = Vec::new();
    for query in queries {
        answers.push(answer(&client, query).await?);
    }
    client.cancel().await?;
    task.await?;
    Ok(answers)
}

#[tokio::test]
async fn a_walk_keeps_its_project_rows_past_edges_the_index_does_not_offer() -> TestResult {
    let answers = answers_past_unoffered_edges(&[
        "SELECT ?to { <rift://symbol/rust/fixture#load> :calls+ ?to }",
    ])
    .await?;
    assert_eq!(
        targets(&answers[0])?,
        BTreeSet::from([
            "rift://symbol/rust/demo#beacon".to_owned(),
            "rift://symbol/rust/fixture#helper".to_owned(),
        ]),
        "{answers:?}"
    );
    Ok(())
}

/// Without a row nothing was found. A count and an `ASK` state something about every edge, so
/// neither is answered from the edges that are left.
#[tokio::test]
async fn a_walk_without_a_row_past_unoffered_edges_finds_no_results() -> TestResult {
    let answers = answers_past_unoffered_edges(&[
        "SELECT ?to { <rift://symbol/rust/fixture#load> :calls/:calls ?to }",
        "SELECT (COUNT(?to) AS ?count) { <rift://symbol/rust/fixture#load> :calls+ ?to }",
        "ASK { <rift://symbol/rust/fixture#load> :calls/:calls ?to }",
    ])
    .await?;
    assert_eq!(answers.len(), 3, "{answers:?}");
    for answer in &answers {
        assert_eq!(answer["outcome"], "unavailable", "{answer}");
        assert_eq!(answer["reason"], "no_results_found", "{answer}");
    }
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
    assert_eq!(sources[0]["path"], "core/src/fs.rs", "{answer}");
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

/// The index holds the source but gives no edges: the uses of the project stay, and no
/// direction shows a zero the index never stated.
#[tokio::test]
async fn a_library_source_without_index_edges_shows_the_uses_of_the_project_alone() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        edges: global_api::EdgeFixture::Unavailable,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let used = standard_symbols(&client).await?;
    let edges = &used["symbols"][0]["sources"][0]["edges"];
    assert_eq!(edges["in"]["total"], 1, "{used}");
    assert_eq!(
        edges["in"]["items"][0]["symbol"], "rift://symbol/rust/fixture#load",
        "{used}"
    );
    assert!(edges.get("out").is_none(), "{used}");

    let unused = symbols_of(
        &client,
        json!({ "symbol": "rift://symbol/rust/std/fs#read_dir" }),
    )
    .await?;
    let source = &unused["symbols"][0]["sources"][0];
    assert!(source["source"].is_string(), "{unused}");
    assert!(source.get("edges").is_none(), "{unused}");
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

/// A package and a runtime can supply the same address.
#[tokio::test]
async fn a_shared_address_reports_uses_without_choosing_an_owner() -> TestResult {
    let files = [
        (
            "package.json",
            r#"{"name":"app","dependencies":{"test":"^3.3.0"}}"#,
        ),
        (
            "a.mjs",
            "import { describe } from 'node:test';\ndescribe('runtime');\n",
        ),
        (
            "b.mjs",
            "import { describe } from 'test';\ndescribe('package');\n",
        ),
    ];
    let (_directory, client, task) = served_workspace(&files, None).await?;
    let request = json!({"symbol": "rift://symbol/javascript/test#describe"});
    let symbols = symbols_of(&client, request.clone()).await?;
    let entry = &symbols["symbols"][0];
    assert_eq!(entry["undeclared"], true, "{symbols}");
    assert!(
        entry.get("library").is_none() && entry.get("closest").is_none(),
        "{symbols}"
    );
    let text = tool_text(&client, "symbols", &request).await?;
    assert!(text.contains("The project uses this symbol"), "{text}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// A distribution of the same name cannot explain away the closed project folder.
#[cfg(unix)]
#[tokio::test]
async fn a_closed_project_folder_takes_precedence_over_a_package_with_uses() -> TestResult {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt as _;
    let files = [
        (
            "pyproject.toml",
            "[project]\nname='app'\nversion='0.1.0'\ndependencies=['greeting==1.0.0']\n",
        ),
        ("greeting/core.py", "def greet(): pass\n"),
        (
            "app.py",
            "from greeting.core import greet\n\ndef hello():\n    greet()\n",
        ),
    ];
    let (directory, client, task) =
        workspace_client::served_prepared_workspace(&files, None, |root| {
            fs::set_permissions(root.join("greeting"), Permissions::from_mode(0o000))
                .expect("close folder");
        })
        .await?;
    let target = "rift://symbol/python/greeting/core#greet";
    let caller = "rift://symbol/python/app#hello";
    let incoming = json!({"symbol": target, "direction": "in"});
    let symbols = symbols_of(&client, json!({"symbol": target})).await?;
    let edges = first_edges(&client, &incoming).await?;
    let text = tool_text(&client, "edges", &incoming).await?;
    fs::set_permissions(
        directory.path().join("greeting"),
        Permissions::from_mode(0o755),
    )?;
    for answer in [&symbols, &edges] {
        let entry = &answer["symbols"][0];
        assert_eq!(entry["unreadable"]["path"], "greeting", "{answer}");
        assert!(entry.get("library").is_none(), "{answer}");
    }
    assert!(
        text.contains("folder greeting cannot be opened") && text.contains(caller),
        "{text}"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_package_use_selects_only_the_callers_locked_release() -> TestResult {
    let files = [
        (
            "Cargo.toml",
            "[package]\nname='fixture'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nanyhow='1'\n",
        ),
        (
            "Cargo.lock",
            "version = 4\n[[package]]\nname='fixture'\nversion='0.1.0'\n\
         dependencies=['anyhow 1.0.105']\n[[package]]\nname='anyhow'\nversion='1.0.100'\n\
         source='registry+https://github.com/rust-lang/crates.io-index'\n\
         [[package]]\nname='anyhow'\nversion='1.0.105'\n\
         source='registry+https://github.com/rust-lang/crates.io-index'\n",
        ),
        (
            "src/lib.rs",
            "pub fn load() -> anyhow::Result<()> { Ok(()) }\n",
        ),
    ];
    let global = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        empty: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) =
        served_workspace(&files, Some(default_limits(&global.endpoint))).await?;
    let address = "rift://symbol/rust/anyhow#Result";
    let project = symbols_of(&client, json!({"symbol": address})).await?;
    assert_eq!(
        project["symbols"][0]["library"]["version"], "1.0.105",
        "{project}"
    );
    let other = symbols_of(
        &client,
        json!({
            "symbol": address, "context": "package=pkg:cargo/anyhow@1.0.100"
        }),
    )
    .await?;
    assert!(other["symbols"][0].get("closest").is_some(), "{other}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_used_package_symbol_survives_an_empty_global_answer() -> TestResult {
    assert_used_package_symbol(global_api::FixtureOptions {
        empty: true,
        ..global_api::FixtureOptions::default()
    })
    .await
}

#[tokio::test]
async fn a_used_package_symbol_survives_a_global_503() -> TestResult {
    assert_used_package_symbol(global_api::FixtureOptions {
        problem: Some(axum::http::StatusCode::SERVICE_UNAVAILABLE),
        ..global_api::FixtureOptions::default()
    })
    .await
}

/// A package address used in a return type stays readable as a name when the global index
/// has no declaration. A misspelling in that package has no such use.
async fn assert_used_package_symbol(options: global_api::FixtureOptions) -> TestResult {
    let empty = options.empty;
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2024'\n\
             [dependencies]\nanyhow = '1.0.105'\n",
        ),
        (
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = 'fixture'\nversion = '0.1.0'\n\
             dependencies = ['anyhow']\n\n[[package]]\nname = 'anyhow'\nversion = '1.0.105'\n\
             source = 'registry+https://github.com/rust-lang/crates.io-index'\n",
        ),
        ("src/lib.rs", "pub mod config;\n"),
        (
            "src/config.rs",
            "pub struct Config;\npub fn load_config(_: &str) -> anyhow::Result<Config> { Ok(Config) }\n",
        ),
    ];
    let used = "rift://symbol/rust/anyhow#Result";
    let absent = "rift://symbol/rust/anyhow#Reslut";
    let caller = "rift://symbol/rust/fixture/config#load_config";
    let package = json!({"name": "anyhow", "version": "1.0.105"});
    let global = global_api::GlobalFixture::start_with(options).await?;
    let (_directory, client, task) =
        served_workspace(&files, Some(default_limits(&global.endpoint))).await?;
    captured_seed(&client, "load_config", "src/config.rs").await?;
    let outgoing = settled_edges(&client, &json!({"symbol": caller, "direction": "out"})).await?;
    let written = written_rows(&outgoing)?;
    assert!(
        written
            .iter()
            .any(|row| row[0] == "has_type" && row[1] == used),
        "{outgoing}"
    );
    let incoming_request = json!({"symbol": used, "direction": "in"});
    let incoming = first_edges(&client, &incoming_request).await?;
    let entry = &incoming["symbols"][0];
    let rows = entry["edges"]["in"]["items"]
        .as_array()
        .ok_or("incoming uses")?;
    assert!(
        rows.iter()
            .any(|row| row["kind"] == "has_type" && row["symbol"] == caller),
        "{incoming}"
    );
    let symbols_request = json!({"symbol": [used, absent]});
    for (tool, request) in [("symbols", &symbols_request), ("edges", &incoming_request)] {
        let text = tool_text(&client, tool, request).await?;
        assert!(
            text.contains(&format!("{used} belongs to anyhow 1.0.105.")),
            "{text}"
        );
        let explanation = if tool == "symbols" {
            "Rift cannot read its declaration now. `edges` lists its uses in the project."
        } else {
            "Rift cannot read its declaration now. Only uses that Rift's own analysis finds"
        };
        assert!(text.contains(explanation), "{text}");
        if tool == "symbols" {
            assert!(
                text.contains(&format!("{absent} does not exist.")),
                "{text}"
            );
        }
    }
    let symbols = symbols_of(&client, symbols_request).await?;
    assert_eq!(symbols["symbols"][0]["library"], package, "{symbols}");
    assert_eq!(entry["library"], package, "{incoming}");
    let symbols = if empty {
        json!([used, absent])
    } else {
        json!(used)
    };
    let release = symbols_of(
        &client,
        json!({
            "symbol": symbols,
            "context": "package=pkg:cargo/anyhow@1.0.105"
        }),
    )
    .await?;
    assert_eq!(release["symbols"][0]["library"], package, "{release}");
    if empty {
        assert!(release["symbols"][1].get("library").is_none(), "{release}");
        assert!(release["symbols"][1].get("closest").is_some(), "{release}");
    }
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
    tool_text(client, "symbols", &request).await
}

async fn tool_text(client: &Client, tool: &'static str, request: &Value) -> TestResult<String> {
    let result = client
        .call_tool(workspace_client::tool_request(tool, request))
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
         timeouts.request = \"60s\"\ntimeouts.connect = \"5s\"\n\n\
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
         timeouts.request = \"60s\"\ntimeouts.connect = \"5s\"\n\n\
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
         timeouts.request = \"60s\"\ntimeouts.connect = \"5s\"\n\n\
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

/// The project uses no `helper_beacon`, so only the search itself asks for it. A private npm
/// package of the crate's name does not hold the request back.
#[tokio::test]
async fn a_search_asks_a_crate_beside_a_private_npm_package_of_its_name() -> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = format!("[global]\nendpoint = \"{}\"\n", fixture.endpoint);
    let mut files = DEMO_FILES.to_vec();
    files.push((
        "package.json",
        r#"{"name":"fixture","version":"0.1.0","dependencies":{"demo":"2.0.0"}}"#,
    ));
    files.push((
        "package-lock.json",
        r#"{"name":"fixture","version":"0.1.0","lockfileVersion":3,"packages":{
            "":{"name":"fixture","version":"0.1.0","dependencies":{"demo":"2.0.0"}},
            "node_modules/demo":{"version":"2.0.0","resolved":"https://npm.private.example.test/demo/-/demo-2.0.0.tgz"}}}"#,
    ));
    let (_directory, client, task) = served_workspace(&files, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    let symbol = "rift://symbol/rust/demo#helper_beacon";
    let query = format!("SELECT ?from {{ ?from :calls <{symbol}> }}");
    let result = client
        .call_tool(workspace_client::tool_request(
            "search",
            &json!({"query": query}),
        ))
        .await?;
    let asked = fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| request.uri.ends_with("/symbols"))
        .map(|request| request.body.unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert!(
        asked
            .iter()
            .any(|body| body.contains(symbol) && body.contains("cargo/demo@1.0.0")),
        "{asked:?}: {result:?}"
    );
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
        assert_eq!(asked, Vec::<String>::new(), "{case}: the project holds it");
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
    let query = "SELECT ?name { <rift://symbol/python/greeting#hello> :name ?name }";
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

#[tokio::test]
async fn a_search_asks_only_the_dependency_that_can_hold_the_symbol() -> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = format!("[global]\nendpoint = \"{}\"\n", fixture.endpoint);
    let registry = "registry+https://github.com/rust-lang/crates.io-index";
    let lock = format!(
        "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n\n\
         [[package]]\nname = \"demo\"\nversion = \"1.0.0\"\nsource = \"{registry}\"\n\n\
         [[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"{registry}\"\n"
    );
    let (_directory, client, task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\ndemo = \"1\"\nserde = \"1\"\n",
            ),
            ("Cargo.lock", &lock),
            (
                "src/lib.rs",
                "pub fn local_beacon() {\n    demo::beacon();\n}\n",
            ),
        ],
        Some(configuration),
    )
    .await?;
    let seed = captured_seed(&client, "local_beacon", "src/lib.rs").await?;
    let name = format!("SELECT ?found {{ <{seed}> :name ?found }}");
    let callers = "SELECT ?found { ?found :calls <rift://symbol/rust/demo#beacon> }".to_owned();
    for (query, found, asked) in [
        (name, "local_beacon", false),
        (callers, seed.as_str(), true),
    ] {
        let answered = answer(&client, &query).await?;
        let rows = workspace_client::query::rows(&answered)?;
        assert_eq!(rows.len(), 1, "{query}: {answered}");
        assert_eq!(rows[0]["found"]["value"], found, "{query}: {answered}");
        let requests = fixture.requests().await;
        assert_eq!(!requests.is_empty(), asked, "{query}: {requests:?}");
        for request in requests {
            let body = request.body.unwrap_or_default().to_string();
            assert!(
                !request.uri.ends_with("/symbols") || body.contains("cargo/demo@1.0.0"),
                "{query}: {body}"
            );
        }
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// npm `util` in the lockfile and the Node.js module of that name share an address, and the
/// package does not hold `promisify`.
#[tokio::test]
async fn a_search_asks_node_after_a_package_of_the_modules_name() -> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = format!("[global]\nendpoint = \"{}\"\n", fixture.endpoint);
    let (_directory, client, task) = served_workspace(
        &[
            // No request names an address of a package whose registry is unknown.
            (".npmrc", "registry=https://registry.npmjs.org/\n"),
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","volta":{"node":"22.3.0"},"dependencies":{"util":"0.12.5"}}"#,
            ),
            (
                "package-lock.json",
                r#"{"name":"app","version":"1.0.0","lockfileVersion":3,"packages":{
                    "":{"name":"app","version":"1.0.0","dependencies":{"util":"0.12.5"}},
                    "node_modules/util":{"version":"0.12.5","resolved":"https://registry.npmjs.org/util/-/util-0.12.5.tgz"}}}"#,
            ),
            ("src/app.js", "export function hello() {}\n"),
        ],
        Some(configuration),
    )
    .await?;
    captured_seed(&client, "hello", "src/app.js").await?;
    let query = "SELECT ?from { ?from :calls <rift://symbol/javascript/util#promisify> }";
    let result = client
        .call_tool(workspace_client::tool_request(
            "search",
            &json!({"query": query}),
        ))
        .await?;
    let asked = fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| request.uri.ends_with("/symbols"))
        .map(|request| request.body.unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert_eq!(asked.len(), 2, "{asked:?}: {result:?}");
    assert!(asked[0].contains("npm/util@0.12.5"), "{asked:?}");
    assert!(asked[1].contains("stdlib/node@22.3.0"), "{asked:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_symbol_no_locked_package_is_known_to_hold_asks_for_the_package() -> TestResult {
    let fixture = global_api::GlobalFixture::start(global_api::SymbolFixture::Valid).await?;
    let configuration = format!("[global]\nendpoint = \"{}\"\n", fixture.endpoint);
    let lock = python_lock(
        "[[package]]\nname = 'pyyaml'\nversion = '6.0.3'\nsource = {registry = 'https://pypi.org/simple'}\n",
    );
    let (_directory, client, task) = served_workspace(
        &[
            (
                "pyproject.toml",
                "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['pyyaml>=6']\n",
            ),
            ("uv.lock", &lock),
            ("app.py", "def hello():\n    return 1\n"),
        ],
        Some(configuration),
    )
    .await?;
    captured_seed(&client, "hello", "app.py").await?;
    let query = "SELECT ?name { <rift://symbol/python/yaml#load> :name ?name }";
    let result = client
        .call_tool(workspace_client::tool_request(
            "search",
            &json!({"query": query}),
        ))
        .await?;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let text = serde_json::to_string(&result.content)?;
    assert!(
        text.contains("no locked package is known to hold `yaml`; name the package in `context`"),
        "{text}"
    );
    let requests = fixture.requests().await;
    assert!(requests.is_empty(), "{requests:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn every_read_of_a_project_symbol_answers_while_the_global_index_is_down() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        problem: Some(axum::http::StatusCode::SERVICE_UNAVAILABLE),
        ..global_api::FixtureOptions::default()
    })
    .await?;
    // The engine places `greet` in the installed package, so a walk asks for its name.
    let configuration = format!(
        "[source]\nexclude = ['.venv/**']\n[languages.python.lsp]\nembedded = 'ty'\n\
         [global]\nendpoint = \"{}\"\n",
        fixture.endpoint
    );
    let lock = python_lock("");
    let site = if cfg!(windows) {
        ".venv/Lib/site-packages"
    } else {
        ".venv/lib/python3.12/site-packages"
    };
    let (package, module, record) = (
        format!("{site}/greeting/__init__.py"),
        format!("{site}/greeting/core.py"),
        format!("{site}/greeting-1.0.0.dist-info/RECORD"),
    );
    let (_directory, client, task) = served_workspace(
        &[
            (
                "pyproject.toml",
                "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['greeting>=1']\n",
            ),
            ("uv.lock", &lock),
            (
                ".venv/pyvenv.cfg",
                "home = /usr/bin\nversion_info = 3.12.4\n",
            ),
            (&package, ""),
            (&module, "def greet():\n    return None\n"),
            (
                &record,
                "greeting/__init__.py,,\ngreeting/core.py,,\ngreeting-1.0.0.dist-info/RECORD,,\n",
            ),
            (
                "app.py",
                "import json\nfrom greeting.core import greet\n\n\ndef hello():\n    greet()\n    return json.dumps(1)\n\n\ndef entry():\n    return hello()\n",
            ),
        ],
        Some(configuration),
    )
    .await?;
    let hello = captured_seed(&client, "hello", "app.py").await?;
    let entry = captured_seed(&client, "entry", "app.py").await?;
    for (tool, arguments, expected) in [
        (
            "search",
            json!({"query": format!("SELECT ?name {{ <{hello}> :name ?name }}")}),
            "hello",
        ),
        (
            "search",
            json!({"query": format!("SELECT ?to {{ <{hello}> :calls ?to }}")}),
            "rift://symbol/python/greeting/core#greet",
        ),
        (
            "search",
            json!({"query": format!("SELECT ?to {{ <{entry}> :calls+ ?to }}")}),
            "rift://symbol/python/greeting/core#greet",
        ),
        (
            "search",
            json!({"query": format!("SELECT ?to {{ <{hello}> :references ?to }}")}),
            "rift://symbol/python/greeting/core#greet",
        ),
        (
            "search",
            json!({"query": "SELECT ?to { ?from :calls ?to . ?edge a :Edge; :from ?from; :to ?to; :kinds :calls; :provider 'engine' }"}),
            "rift://symbol/python/greeting/core#greet",
        ),
        (
            "search",
            json!({"query": format!("SELECT ?from {{ ?from :references <{hello}> }}")}),
            entry.as_str(),
        ),
        (
            "search",
            json!({"query": "SELECT ?from { ?from :calls <rift://symbol/python/greeting/core#greet> }"}),
            hello.as_str(),
        ),
        ("symbols", json!({"symbol": hello}), "def hello"),
        (
            "edges",
            json!({"symbol": hello, "direction": "out"}),
            "rift://symbol/python/json#dumps",
        ),
        ("flows", json!({"from": entry, "to": hello}), hello.as_str()),
        (
            "sources",
            json!({"source": "rift://source?namespace=local&path=app.py"}),
            "def hello",
        ),
    ] {
        let answered = workspace_client::call_retrying_acceptance(
            &client,
            workspace_client::tool_request(tool, &arguments),
        )
        .await?
        .to_string();
        assert!(
            answered.contains(expected),
            "{tool} {arguments}: {answered}"
        );
    }
    let named = fixture
        .requests()
        .await
        .into_iter()
        .filter_map(|request| request.body)
        .filter(|body| body.to_string().contains("rift://symbol/python/app"))
        .collect::<Vec<_>>();
    assert!(named.is_empty(), "{named:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// A worktree whose `.venv` links to the environment of the main checkout keeps the edges
/// the engine finds into the packages installed there.
#[cfg(unix)]
#[tokio::test]
async fn a_call_into_a_package_of_a_linked_environment_keeps_its_edge() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        problem: Some(axum::http::StatusCode::SERVICE_UNAVAILABLE),
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[source]\nexclude = ['.venv/**']\n[languages.python.lsp]\nembedded = 'ty'\n\
         [global]\nendpoint = \"{}\"\n",
        fixture.endpoint
    );
    let shared = tempfile::tempdir()?;
    let environment = shared.path().join("environment");
    let (_directory, client, task) = workspace_client::served_prepared_workspace(
        &[
            (
                "pyproject.toml",
                "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['greeting>=1']\n",
            ),
            ("uv.lock", &python_lock("")),
            (
                ".venv/pyvenv.cfg",
                "home = /usr/bin\nversion_info = 3.12.4\n",
            ),
            (
                ".venv/lib/python3.12/site-packages/greeting/__init__.py",
                "",
            ),
            (
                ".venv/lib/python3.12/site-packages/greeting/core.py",
                "def greet():\n    return None\n",
            ),
            (
                ".venv/lib/python3.12/site-packages/greeting-1.0.0.dist-info/RECORD",
                "greeting/__init__.py,,\ngreeting/core.py,,\ngreeting-1.0.0.dist-info/RECORD,,\n",
            ),
            (
                "app.py",
                "from greeting.core import greet\n\n\ndef hello():\n    greet()\n",
            ),
        ],
        Some(configuration),
        |root| {
            let written = root.join(".venv");
            std::fs::rename(&written, &environment).expect("the environment moves out");
            std::os::unix::fs::symlink(&environment, &written).expect("the environment is linked");
        },
    )
    .await?;
    let hello = captured_seed(&client, "hello", "app.py").await?;
    let query = "SELECT ?from ?to { ?from :calls ?to . ?edge a :Edge; :from ?from; :to ?to; \
                 :kinds :calls; :provider 'engine' }";
    let answered = workspace_client::call_retrying_acceptance(
        &client,
        workspace_client::tool_request("search", &json!({"query": query})),
    )
    .await?
    .to_string();
    for end in [hello.as_str(), "rift://symbol/python/greeting/core#greet"] {
        assert!(answered.contains(end), "{end}: {answered}");
    }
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
async fn with_the_global_index_off_a_flow_ends_at_the_name_of_a_library_symbol() -> TestResult {
    let workspace =
        served_workspace(&TASK_FILES, Some("[global]\nenabled = false\n".to_owned())).await?;
    captured_seed(&workspace.1, "load", "src/lib.rs").await?;
    let (_directory, client, task) = workspace;
    assert_named_flow(&client, STD_READ).await?;
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// Whether the `flows` read from `load` to `to` failed, and the text of its answer.
async fn load_flows_text(client: &Client, to: &str) -> TestResult<(bool, String)> {
    let request = json!({"from": "rift://symbol/rust/fixture#load", "to": to});
    let result = client
        .call_tool(workspace_client::tool_request("flows", &request))
        .await?;
    let text = result
        .content
        .iter()
        .find_map(|content| content.as_text().map(|text| text.text.clone()))
        .ok_or("the flows answer has no text")?;
    Ok((result.is_error == Some(true), text))
}

/// Asserts that `flows` from `load` to `to` answers an empty page naming the pair.
async fn assert_no_flow(client: &Client, to: &str) -> TestResult {
    let answer = load_flows(client, to).await?;
    assert_eq!(answer["flows"], json!([]), "{answer}");
    assert_eq!(answer["total"], 0, "{answer}");
    assert_eq!(answer["pages"], 0, "{answer}");
    let (failed, text) = load_flows_text(client, to).await?;
    assert!(!failed, "{text}");
    assert_eq!(
        text.lines().next(),
        Some(format!("no flow from rift://symbol/rust/fixture#load to {to}").as_str()),
        "{text}"
    );
    Ok(())
}

/// Asserts that the one flow from `load` to `to` is the call that names it: the last step has
/// no file, line or release.
async fn assert_named_flow(client: &Client, to: &str) -> TestResult {
    let answer = load_flows(client, to).await?;
    assert_eq!(answer["total"], 1, "{answer}");
    let steps = &answer["flows"][0]["steps"];
    assert_eq!(steps.as_array().map(Vec::len), Some(2), "{answer}");
    assert_eq!(steps[1], json!({"symbol": to, "kind": "calls"}), "{answer}");
    let (failed, text) = load_flows_text(client, to).await?;
    assert!(!failed, "{text}");
    assert!(text.contains(&format!("calls | {to}\n")), "{text}");
    Ok(())
}

#[tokio::test]
async fn a_flow_to_a_project_symbol_sends_no_standard_library_request() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"60s\"\ntimeouts.connect = \"5s\"\n",
        fixture.endpoint
    );
    let files = [
        TASK_FILES[0],
        TASK_FILES[1],
        (
            "src/lib.rs",
            "pub fn load() { let _ = std::fs::read_to_string(\"a\"); parse(); }\n\
             pub fn parse() {}\n",
        ),
    ];
    let (_directory, client, task) = served_workspace(&files, Some(configuration)).await?;
    captured_seed(&client, "load", "src/lib.rs").await?;
    let answer = load_flows(&client, "rift://symbol/rust/fixture#parse").await?;
    assert_eq!(answer["total"], 1, "{answer}");
    assert_eq!(standard_requests(&fixture).await, 0);
    let answer = load_flows(&client, STD_READ).await?;
    assert_eq!(answer["total"], 1, "{answer}");
    assert_eq!(standard_requests(&fixture).await, 1);
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn an_index_that_answers_nothing_leaves_a_flow_to_the_written_name() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        problem: Some(reqwest::StatusCode::SERVICE_UNAVAILABLE),
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    assert_named_flow(&client, STD_READ).await?;
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_standard_library_symbol_no_call_reaches_has_no_flow() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    assert_no_flow(&client, "rift://symbol/rust/std/fs#remove_file").await?;
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn a_flow_to_a_std_address_ends_there_when_core_defines_it() -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        rust_standard_library: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let (_directory, client, task) = served_task(&fixture, "").await?;
    let answer = load_flows(&client, STD_READ).await?;
    let steps = &answer["flows"][0]["steps"];
    assert_eq!(steps.as_array().map(Vec::len), Some(2), "{answer}");
    assert_eq!(steps[1]["symbol"], STD_READ, "{answer}");
    assert_eq!(steps[1]["release"], "stdlib/rust@1.98.1", "{answer}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// Asserts that with an index without a single symbol `flows` from `used_by`, which calls
/// `to`, ends at that name, and from `unused_by`, which does not, answers an empty page.
async fn assert_flows_with_an_empty_index(
    files: &[(&str, &str)],
    (used_by, unused_by): (&str, &str),
    to: &str,
) -> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        empty: true,
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\
         timeouts.request = \"60s\"\ntimeouts.connect = \"5s\"\n",
        fixture.endpoint
    );
    let (_directory, client, task) = served_workspace(files, Some(configuration)).await?;
    let source = files.last().ok_or("a source file")?.0;
    // The second read of a start takes the answer the server holds.
    for name in [used_by, used_by, unused_by] {
        let from = captured_seed(&client, name, source).await?;
        let answer = workspace_client::call_retrying_acceptance(
            &client,
            workspace_client::tool_request("flows", &json!({"from": from, "to": to})),
        )
        .await?;
        let flows = answer["flows"].as_array().ok_or("flows")?;
        assert_eq!(flows.is_empty(), name == unused_by, "{name}: {answer}");
        for flow in flows {
            let last = &flow["steps"][1];
            assert_eq!(last["symbol"], to, "{name}: {answer}");
            assert!(last.get("path").is_none(), "{name}: {answer}");
        }
    }
    let asked = fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| request.uri.ends_with("/symbols"))
        .filter_map(|request| request.body)
        .filter(|body| body.to_string().contains(to))
        .count();
    assert_eq!(asked, 1, "the index is asked for {to} once");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn an_empty_index_leaves_a_flow_to_a_name_of_the_rust_standard_library() -> TestResult {
    let files = [
        TASK_FILES[0],
        TASK_FILES[1],
        (
            "src/lib.rs",
            "pub fn load() { let _ = std::fs::read_to_string(\"a\"); }\npub fn idle() {}\n",
        ),
    ];
    assert_flows_with_an_empty_index(&files, ("load", "idle"), STD_READ).await
}

#[tokio::test]
async fn an_empty_index_leaves_a_flow_to_a_name_of_the_python_standard_library() -> TestResult {
    let files = [
        (
            "pyproject.toml",
            "[project]\nname = 'app'\nversion = '0.1.0'\n",
        ),
        (
            ".venv/pyvenv.cfg",
            "home = /usr/bin\nversion_info = 3.12.4\n",
        ),
        (
            "app.py",
            "import json\n\n\ndef load():\n    return json.dumps(1)\n\n\n\
             def idle():\n    return 1\n",
        ),
    ];
    let dumps = "rift://symbol/python/json#dumps";
    assert_flows_with_an_empty_index(&files, ("load", "idle"), dumps).await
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

/// Only the second page names the installed function. Its caller comes from the engine.
#[tokio::test]
async fn an_installed_target_on_a_later_search_page_accepts_incoming_edges() -> TestResult {
    let site = if cfg!(windows) {
        ".venv/Lib/site-packages"
    } else {
        ".venv/lib/python3.12/site-packages"
    };
    let lock = python_lock("");
    let (directory, client, task) = served_workspace(&[
        ("pyproject.toml", "[project]\nname='app'\nversion='0.1.0'\ndependencies=['greeting>=1']\n"),
        ("uv.lock", &lock),
        (".venv/pyvenv.cfg", "home = /usr/bin\nversion_info = 3.12.4\n"),
        (&format!("{site}/greeting/__init__.py"), ""),
        (&format!("{site}/greeting/core.py"), "def greet(value):\n    return value\n"),
        (&format!("{site}/greeting-1.0.0.dist-info/RECORD"), "greeting/__init__.py,,\ngreeting/core.py,,\ngreeting-1.0.0.dist-info/RECORD,,\n"),
        ("app.py", "from greeting import core\n\ndef local(): pass\n\ndef hello():\n    local()\n    module = core\n    return module.greet('a')\n"),
    ], Some("[source]\nexclude=['.venv/**']\n[languages.python.lsp]\nembedded='ty'\n[global]\nenabled=false\n".to_owned())).await?;
    let hello = captured_seed(&client, "hello", "app.py").await?;
    let mut params = QueryParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
        query: format!("SELECT DISTINCT ?target {{ <{hello}> :calls ?target }} ORDER BY ?target"),
        max_results: 1,
        page: 1,
        ..QueryParams::default()
    };
    let first = workspace_client::query_after_population(&client, &params).await?;
    assert_eq!(first["total"], 2, "{first}");
    let target = "rift://symbol/python/greeting/core#greet";
    let incoming = json!({"symbol": target, "direction": "in"});
    let hidden = first_edges(&client, &incoming).await?;
    // A closest-name suggestion can name hello even when there are no callers.
    let incoming_edges = &hidden["symbols"][0]["edges"]["in"];
    assert_eq!(incoming_edges["total"], 0, "{hidden}");
    assert_eq!(incoming_edges["items"], json!([]), "{hidden}");
    params.page = 2;
    let second = workspace_client::query_after_population(&client, &params).await?;
    assert_eq!(
        workspace_client::query::iri(&workspace_client::query::rows(&second)?[0], "target")?,
        target
    );
    let shown = first_edges(&client, &incoming).await?;
    let caller = &shown["symbols"][0]["edges"]["in"]["items"][0];
    assert_eq!(caller["symbol"], hello, "{shown}");
    assert_eq!(caller["path"], "app.py", "{shown}");
    let wrong = first_edges(
        &client,
        &json!({"symbol": "rift://symbol/python/greeting/core#grete", "direction":"in"}),
    )
    .await?;
    assert!(
        wrong["symbols"][0]["closest"]
            .as_array()
            .is_some_and(|names| !names.is_empty()),
        "{wrong}"
    );
    // With no outer order, the second evaluation can reuse the first row
    // order. It must still refresh the evidence of the edited dependency.
    params.query = format!("SELECT DISTINCT ?target {{ <{hello}> :calls ?target }}");
    for edit in [false, true] {
        if edit {
            std::fs::write(
                directory.path().join(site).join("greeting/core.py"),
                "def greet(value):\n    return value.upper()\n",
            )?;
            let stale = first_edges(&client, &incoming).await?;
            let incoming_edges = &stale["symbols"][0]["edges"]["in"];
            assert_eq!(incoming_edges["total"], 0, "{stale}");
            assert_eq!(incoming_edges["items"], json!([]), "{stale}");
        }
        let mut printed = false;
        for page in [1, 2] {
            params.page = page;
            let response = workspace_client::query_after_population(&client, &params).await?;
            assert_eq!(response["total"], 2, "{response}");
            if workspace_client::query::iri(
                &workspace_client::query::rows(&response)?[0],
                "target",
            )? == target
            {
                printed = true;
                let incoming = first_edges(&client, &incoming).await?;
                assert_eq!(
                    incoming["symbols"][0]["edges"]["in"]["items"][0]["symbol"], hello,
                    "{incoming}"
                );
            }
        }
        assert!(printed);
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn project_registry_settings_leave_only_public_npm_calls() -> TestResult {
    let files = [
        (
            "package.json",
            r#"{"name":"app","version":"1.0.0","dependencies":{"@std/path":"jsr:^1.0.0","@acme/kit":"1.0.0","zod":"4.6.7"}}"#,
        ),
        (".npmrc", "@acme:registry=https://registry.example.test/\n"),
        (
            "src/app.ts",
            "import { join } from '@std/path'; import { open } from '@acme/kit'; import { parse } from 'zod'; export function run() { join(); open(); parse(1); }",
        ),
    ];
    let (_directory, client, task) = served_workspace(&files, None).await?;
    captured_seed(&client, "run", "src/app.ts").await?;
    let (result, warnings) =
        answer_with_warnings(&client, "SELECT ?to { ?caller :calls ?to }").await?;
    assert_eq!(
        targets(&result)?,
        BTreeSet::from(["rift://symbol/javascript/zod#parse".to_owned()])
    );
    assert!(warns_of(&warnings, "calls"), "{warnings:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn installed_pyyaml_without_a_lockfile_names_the_import_and_call() -> TestResult {
    for (metadata, text) in [
        ("RECORD", "yaml/__init__.py,,\n"),
        ("top_level.txt", "yaml\n"),
    ] {
        let file = format!(".venv/lib/python3.12/site-packages/PyYAML-6.0.3.dist-info/{metadata}");
        let (_directory, client, task) = served_workspace(
            &[
                (
                    "pyproject.toml",
                    "[project]\nname='app'\nversion='1'\ndependencies=['PyYAML==6.0.3']\n",
                ),
                (
                    "app.py",
                    "import yaml\ndef load(text): return yaml.safe_load(text)\n",
                ),
                (&file, text),
            ],
            Some("[source]\nexclude=['.venv/**']\n".to_owned()),
        )
        .await?;
        captured_seed(&client, "load", "app.py").await?;
        assert_edges(
            &client,
            "rift://symbol/python/app",
            "imports",
            &["rift://symbol/python/yaml"],
        )
        .await?;
        assert_edges(
            &client,
            "rift://symbol/python/app#load",
            "calls",
            &["rift://symbol/python/yaml#safe_load"],
        )
        .await?;
        client.cancel().await?;
        task.await?;
    }
    Ok(())
}

#[cfg(test)]
use rift_server::serve_python_engine;
#[cfg(test)]
#[path = "../../rift-server/tests/internal_python_engine.rs"]
mod internal_python_engine;
