//! Shared index facts answer with the selected worktree's paths and source bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rift_core::{LanguageFileSelections, ProjectPath, SourceVisibility, TextFileInclusion};
use rift_history::fixture::{commit_settled, git, init, printed_folder, settle_worktree};
use rift_index::{WorkspaceBase, WorkspaceIndex, WorkspaceIndexLimits, WorkspaceIndexPreparation};
use rift_mcp::{BuildCheckout, ElectedServer, TokenCheck, serve_repository_elected};
use rift_protocol::identity::{SourceAddress, SourceTarget};
use rift_tracing::ScopedRecorder;
use rmcp::ServiceExt as _;
use rmcp::model::{CallToolResult, ReadResourceRequestParams, ResourceContents};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::workspace_client::{TestResult, call_retrying_acceptance, tool_request};

const CONTEXT: &str = "worktree=agent-a";
const SHARED_PATH: &str = "flow.mjs";
const SHARED_TEXT: &str = "export function entry() { middle(); }\nfunction middle() { finish(); }\nfunction finish() { return 'agent-a'; }\n";
const MAIN_EDIT: &str = "export function entry() { finish(); middle(); }\nfunction middle() { finish(); }\nfunction finish() { return 'main-only uncommitted text'; }\n";
const ENTRY: &str = "rift://symbol/javascript/flow#entry";
const FINISH: &str = "rift://symbol/javascript/flow#finish";
const SHARED_QUERY: &str = "SELECT ?symbol ?unit ?source { ?symbol a :Symbol; :kind 'function' . ?element a :SyntaxElement; :of ?symbol; :index 0; :source ?source; :range [ :unit <rift://source?namespace=local&path=flow.mjs>; :unit ?unit ] } ORDER BY ?symbol";

struct Fixture {
    _directory: tempfile::TempDir,
    main: PathBuf,
    agent: PathBuf,
    server: ElectedServer,
    shutdown: CancellationToken,
    main_client: RunningService<RoleClient, ()>,
    agent_client: RunningService<RoleClient, ()>,
}

impl Fixture {
    async fn serve() -> TestResult<Self> {
        let files = [("changed.mjs", "export const value = 1;\n")];
        Self::serve_files(&files, &[("changed.mjs", "export const value = 2;\n")]).await
    }

    /// Serves a main checkout of the shared file and `files`, and a worktree of it that
    /// changed the files `edited` names.
    async fn serve_files(files: &[(&str, &str)], edited: &[(&str, &str)]) -> TestResult<Self> {
        Self::serve_worktree("agent-a", files, edited).await
    }

    /// [`Self::serve_files`] with the worktree in the folder `worktree`, beside the main
    /// checkout `example-project` or below it.
    async fn serve_worktree(
        worktree: &str,
        files: &[(&str, &str)],
        edited: &[(&str, &str)],
    ) -> TestResult<Self> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().join("example-project");
        fs::create_dir(&main)?;
        init(&main);
        fs::write(main.join(SHARED_PATH), SHARED_TEXT)?;
        for (path, text) in files {
            let path = main.join(path);
            fs::create_dir_all(path.parent().ok_or("the file has a folder")?)?;
            fs::write(path, text)?;
        }
        let port = crate::serving_port::assigned_port()?;
        fs::write(
            main.join("rift.toml"),
            format!(
                "{}[server]\nport = {port}\n",
                crate::hermetic_search::HERMETIC_TABLES
            ),
        )?;
        crate::global_api::configure_empty(&main)?;
        let paths = files.iter().map(|(path, _)| *path);
        let paths = paths.chain([SHARED_PATH, "rift.toml"]);
        commit_settled(&main, "add source files", paths.clone());
        let agent = directory.path().join(worktree);
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "agent-a",
                agent.to_str().ok_or("worktree path is UTF-8")?,
                "HEAD",
            ],
        );
        settle_worktree(&agent, paths);
        for (path, text) in edited {
            fs::write(agent.join(path), text)?;
        }
        let main = main.canonicalize()?;
        let agent = agent.canonicalize()?;
        let serving =
            rift_mcp::repository::repository_serving(&main).ok_or("fixture repository")?;
        let shutdown = CancellationToken::new();
        let server = serve_repository_elected(
            serving,
            shutdown.clone(),
            WorkspaceIndexLimits::default(),
            TokenCheck::Skipped,
            BuildCheckout::Unversioned,
        )
        .await?;
        let main_client = connected(&server, &main).await?;
        ready(&main_client, "worktree=.").await?;
        let main_edges = call_retrying_acceptance(
            &main_client,
            tool_request(
                "edges",
                &json!({"symbol": ENTRY, "direction": "out", "context": "worktree=."}),
            ),
        )
        .await?;
        assert!(
            main_edges
                .to_string()
                .contains("rift://symbol/javascript/flow#middle"),
            "main edges: {main_edges}"
        );
        let agent_client = connected(&server, &agent).await?;
        ready(&agent_client, CONTEXT).await?;
        Ok(Self {
            _directory: directory,
            main,
            agent,
            server,
            shutdown,
            main_client,
            agent_client,
        })
    }

    async fn stop(self) -> TestResult {
        self.agent_client.cancel().await?;
        self.main_client.cancel().await?;
        self.shutdown.cancel();
        let (guard, _, stopped) = self.server.stopped(Duration::from_secs(10)).await;
        stopped?;
        drop(guard);
        Ok(())
    }

    async fn answer(&self, tool: &'static str, mut arguments: Value) -> TestResult<Value> {
        arguments["context"] = json!(CONTEXT);
        let result = self
            .agent_client
            .call_tool(tool_request(tool, &arguments))
            .await?;
        assert_ne!(result.is_error, Some(true), "{tool}: {result:?}");
        let body = result
            .structured_content
            .as_ref()
            .ok_or("structured answer")?;
        assert_eq!(body["context"]["value"], CONTEXT, "{tool}: {body}");
        assert_eq!(
            body["context"]["worktree"],
            printed_folder(&self.agent),
            "{tool}: {body}"
        );
        assert!(
            text(&result)?
                .lines()
                .any(|line| line == "context: worktree=agent-a"),
            "{tool}: {result:?}"
        );
        Ok(body.clone())
    }

    async fn source_text(&self, uri: &str) -> TestResult<String> {
        let address = SourceAddress::parse(uri)?;
        assert_eq!(address.selector("worktree"), Some("agent-a"), "{uri}");
        let SourceTarget::Path(path) = address.target() else {
            return Err(format!("a source path: {uri}").into());
        };
        assert_eq!(path, SHARED_PATH, "{uri}");
        let path = self.agent.join(path);
        assert!(path.starts_with(&self.agent), "{}", path.display());
        let bytes = fs::read(&path)?;
        let expected = match address.range() {
            Some(range) => &bytes[usize::try_from(range.start)?..usize::try_from(range.end)?],
            None => bytes.as_slice(),
        };
        assert!(!expected.is_empty(), "{uri}");
        let read = self
            .agent_client
            .read_resource(ReadResourceRequestParams::new(uri))
            .await?;
        let [ResourceContents::TextResourceContents { text, .. }] = read.contents.as_slice() else {
            return Err(format!("one source text: {read:?}").into());
        };
        assert_eq!(text.as_bytes(), expected, "{uri}");
        Ok(text.clone())
    }
}

async fn connected(
    server: &ElectedServer,
    root: &Path,
) -> TestResult<RunningService<RoleClient, ()>> {
    let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
        "http://127.0.0.1:{}/api/mcp",
        server.port()
    ));
    config.custom_headers.insert(
        reqwest::header::HeaderName::from_static("x-rift-workspace-root"),
        reqwest::header::HeaderValue::from_str(root.to_str().ok_or("worktree path is UTF-8")?)?,
    );
    Ok(
        ().serve(StreamableHttpClientTransport::from_config(config))
            .await?,
    )
}

async fn ready(client: &RunningService<RoleClient, ()>, context: &str) -> TestResult {
    let answer = call_retrying_acceptance(
        client,
        tool_request("search", &json!({"query": "ASK {}", "context": context})),
    )
    .await?;
    assert_eq!(answer["answer"]["value"], true, "{answer}");
    Ok(())
}

/// Stages `text` as the shared file of `worktree` and leaves the file itself as it is.
fn stage(worktree: &Path, text: &str) -> TestResult {
    let files = tempfile::tempdir()?;
    fs::write(files.path().join(SHARED_PATH), text)?;
    let folder = files.path().to_str().ok_or("temporary path is UTF-8")?;
    git(worktree, &["--work-tree", folder, "add", SHARED_PATH]);
    Ok(())
}

fn text(result: &CallToolResult) -> TestResult<&str> {
    result
        .content
        .first()
        .and_then(|block| block.as_text())
        .map(|block| block.text.as_str())
        .ok_or_else(|| "answer text".into())
}

fn source_addresses(value: &Value) -> Vec<&str> {
    match value {
        Value::String(value) if value.starts_with("rift://source?") => vec![value],
        Value::Array(values) => values.iter().flat_map(source_addresses).collect(),
        Value::Object(fields) => fields.values().flat_map(source_addresses).collect(),
        _ => Vec::new(),
    }
}

#[tokio::test]
async fn answers_name_the_worktree() -> TestResult {
    let fixture = Fixture::serve().await?;
    let symbols = fixture
        .answer("symbols", json!({"symbol": [ENTRY, FINISH]}))
        .await?;
    let addresses = source_addresses(&symbols);
    assert_eq!(addresses.len(), 2, "{symbols}");
    for uri in &addresses {
        fixture.source_text(uri).await?;
    }
    let edges = fixture
        .answer("edges", json!({"symbol": ENTRY, "direction": "out"}))
        .await?;
    let edge_addresses = source_addresses(&edges);
    assert!(!edge_addresses.is_empty(), "{edges}");
    assert!(
        edges
            .to_string()
            .contains("rift://symbol/javascript/flow#middle"),
        "{edges}"
    );
    for uri in edge_addresses {
        fixture.source_text(uri).await?;
    }
    let flows = fixture
        .answer("flows", json!({"from": addresses[0], "to": addresses[1]}))
        .await?;
    let steps = flows["flows"][0]["steps"].as_array().ok_or("flow steps")?;
    assert_eq!(steps.len(), 3, "{flows}");
    assert_eq!(steps[0]["symbol"], ENTRY, "{flows}");
    assert_eq!(steps[2]["symbol"], FINISH, "{flows}");
    for uri in source_addresses(&flows) {
        fixture.source_text(uri).await?;
    }
    let search = fixture
        .answer("search", json!({"query": SHARED_QUERY}))
        .await?;
    let rows = crate::workspace_client::query::rows(&search)?;
    assert_eq!(rows.len(), 3, "{search}");
    for row in rows {
        let uri = crate::workspace_client::query::iri(row, "unit")?;
        assert_eq!(fixture.source_text(uri).await?, SHARED_TEXT);
        let source = crate::workspace_client::query::literal(row, "source")?;
        assert!(SHARED_TEXT.contains(source), "{row}");
    }
    fixture.stop().await
}

/// Every tool reads the staged files of the worktree its context names: not the files on
/// disk, and not what the main worktree has staged.
#[tokio::test]
async fn a_staged_context_reads_the_staged_files_of_the_worktree_in_every_tool() -> TestResult {
    const ADDED: &str = "rift://symbol/javascript/flow#added";
    let fixture = Fixture::serve().await?;
    stage(
        &fixture.main,
        "export function entry() { finish(); }\nfunction finish() { return 'main'; }\n",
    )?;
    stage(
        &fixture.agent,
        "export function entry() { added(); }\nfunction added() { return 'staged'; }\n",
    )?;
    let read = async |tool: &'static str, mut arguments: Value| -> TestResult<Value> {
        arguments["context"] = json!("worktree=agent-a&staged=true");
        let request = tool_request(tool, &arguments);
        let answer = call_retrying_acceptance(&fixture.agent_client, request).await?;
        assert_eq!(
            answer["context"]["value"], "worktree=agent-a&staged=true",
            "{tool}: {answer}"
        );
        Ok(answer)
    };

    let file = "rift://source?namespace=local&worktree=agent-a&path=flow.mjs";
    let sources = read("sources", json!({"source": file})).await?;
    assert_eq!(
        sources["sources"][0]["text"],
        "export function entry() { added(); }\nfunction added() { return 'staged'; }"
    );

    let symbols = read("symbols", json!({"symbol": ADDED})).await?;
    let [address] = source_addresses(&symbols)[..] else {
        return Err(format!("one staged declaration: {symbols}").into());
    };
    let address = SourceAddress::parse(address)?;
    assert_eq!(address.selector("cached"), Some("true"), "{symbols}");
    assert_eq!(address.selector("worktree"), Some("agent-a"), "{symbols}");

    let edges = read("edges", json!({"symbol": ENTRY, "direction": "out"})).await?;
    let called = edges["symbols"][0]["edges"]["out"].to_string();
    assert!(called.contains(ADDED), "{edges}");
    assert!(!called.contains("#middle"), "{edges}");

    let flows = read("flows", json!({"from": ENTRY, "to": ADDED})).await?;
    let steps = flows["flows"][0]["steps"].as_array().ok_or("flow steps")?;
    assert_eq!(steps.len(), 2, "{flows}");

    // Each page reads the staged files anew, and the second continues the first.
    let functions = "SELECT ?symbol { ?symbol a :Symbol; :kind 'function' } ORDER BY ?symbol";
    for (page, symbol) in [(1, ADDED), (2, ENTRY)] {
        let query = json!({"query": functions, "page": page, "max_results": 1});
        let search = read("search", query).await?;
        let [row] = crate::workspace_client::query::rows(&search)? else {
            return Err(format!("one function on a page: {search}").into());
        };
        let found = crate::workspace_client::query::iri(row, "symbol")?;
        assert_eq!(found, symbol, "page {page}: {search}");
    }
    fixture.stop().await
}

/// A module with two candidates doubles the readings of a query over edges, so a few modules
/// are enough to pass the bound of one read, and one is enough to leave a count undecided.
#[tokio::test]
async fn an_untouched_worktree_of_many_modules_answers_queries_over_edges_as_main() -> TestResult {
    const EDGES: [&str; 2] = [
        "SELECT ?f ?t { ?f :contains ?t }",
        "SELECT ?f ?t { ?f a :Symbol; :contains ?t }",
    ];
    const COUNT: &str = "SELECT (COUNT(?usage) AS ?n) { ?symbol :usages ?usage }";
    const PYTHON: &str = "def f():\n    return 1\n\n\nf()\n";
    const RUST: &str = "pub fn f() -> u8 {\n    1\n}\n";
    let python = [
        ("m0.py", PYTHON),
        ("m1.py", PYTHON),
        ("m2.py", PYTHON),
        ("m3.py", PYTHON),
        ("m4.py", PYTHON),
        ("m5.py", PYTHON),
        ("m6.py", PYTHON),
        ("m7.py", PYTHON),
    ];
    let rust = [
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod m0;\npub mod m1;\npub mod m2;\npub mod m3;\npub mod m4;\npub mod m5;\npub mod m6;\npub mod m7;\n",
        ),
        ("src/m0.rs", RUST),
        ("src/m1.rs", RUST),
        ("src/m2.rs", RUST),
        ("src/m3.rs", RUST),
        ("src/m4.rs", RUST),
        ("src/m5.rs", RUST),
        ("src/m6.rs", RUST),
        ("src/m7.rs", RUST),
    ];
    for (package, files) in [("python", &python[..]), ("rust/beacon", &rust[..])] {
        let fixture = Fixture::serve_files(files, &[]).await?;
        for query in EDGES.into_iter().chain([COUNT]) {
            let main = call_retrying_acceptance(
                &fixture.main_client,
                tool_request(
                    "search",
                    &json!({"query": query, "context": "worktree=.", "max_results": 100}),
                ),
            )
            .await?;
            let worktree = fixture
                .answer("search", json!({"query": query, "max_results": 100}))
                .await?;
            let rows = |answer: &Value| -> TestResult<BTreeSet<String>> {
                let rows = crate::workspace_client::query::rows(answer)?;
                Ok(rows.iter().map(ToString::to_string).collect())
            };
            let expected = rows(&main)?;
            for module in 0..8 {
                let function = format!("rift://symbol/{package}/m{module}#f");
                assert!(
                    query == COUNT || expected.iter().any(|row| row.contains(&function)),
                    "{function}: {main}"
                );
            }
            assert_eq!(rows(&worktree)?, expected, "{query}: {worktree}");
        }
        fixture.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_file_text_is_the_worktrees() -> TestResult {
    let fixture = Fixture::serve().await?;
    let before = fixture
        .answer("symbols", json!({"symbol": [ENTRY, FINISH]}))
        .await?;
    let addresses = source_addresses(&before);
    assert_eq!(addresses.len(), 2, "{before}");
    let uri = addresses[0];
    let expected = fixture.source_text(uri).await?;
    let search_before = fixture
        .answer("search", json!({"query": SHARED_QUERY}))
        .await?;
    let edges_before = fixture
        .answer("edges", json!({"symbol": ENTRY, "direction": "out"}))
        .await?;
    let flows_before = fixture
        .answer("flows", json!({"from": uri, "to": addresses[1]}))
        .await?;
    assert_eq!(
        flows_before["flows"][0]["steps"]
            .as_array()
            .ok_or("flow steps")?
            .len(),
        3
    );

    fs::write(fixture.main.join(SHARED_PATH), MAIN_EDIT)?;
    assert_eq!(fixture.source_text(uri).await?, expected);
    let main = call_retrying_acceptance(
        &fixture.main_client,
        tool_request(
            "search",
            &json!({"query": SHARED_QUERY, "context": "worktree=."}),
        ),
    )
    .await?;
    let rows = crate::workspace_client::query::rows(&main)?;
    assert!(
        rows.iter().any(|row| row["source"]["value"]
            == "function finish() { return 'main-only uncommitted text'; }"),
        "{main}"
    );

    let after = fixture
        .answer("symbols", json!({"symbol": [ENTRY, FINISH]}))
        .await?;
    assert_eq!(after["symbols"], before["symbols"]);
    assert_eq!(fixture.source_text(uri).await?, expected);
    let search_after = fixture
        .answer("search", json!({"query": SHARED_QUERY}))
        .await?;
    assert_eq!(search_after["answer"], search_before["answer"]);
    let edges_after = fixture
        .answer("edges", json!({"symbol": ENTRY, "direction": "out"}))
        .await?;
    assert_eq!(edges_after["symbols"], edges_before["symbols"]);
    let flows_after = fixture
        .answer("flows", json!({"from": uri, "to": addresses[1]}))
        .await?;
    assert_eq!(flows_after["flows"], flows_before["flows"]);
    for uri in source_addresses(&edges_after)
        .into_iter()
        .chain(source_addresses(&flows_after))
    {
        fixture.source_text(uri).await?;
    }
    assert_eq!(
        fs::read_to_string(fixture.agent.join(SHARED_PATH))?,
        SHARED_TEXT
    );
    fixture.stop().await
}

/// A worktree below the main checkout's `.rift` folder, whose own `.gitignore` leaves out
/// everything in it, holds each of its files: unchanged, edited and untracked, before the
/// server opens it and while it is served.
#[tokio::test]
async fn a_worktree_below_the_ignored_state_folder_holds_all_its_files() -> TestResult {
    const MIDDLE: &str = "rift://symbol/javascript/flow#middle";
    const FUNCTIONS: &str =
        "SELECT ?symbol { ?symbol a :Symbol; :kind 'function' } ORDER BY ?symbol";
    let fixture = Fixture::serve_worktree(
        "example-project/.rift/worktrees/agent-a",
        &[("changed.mjs", "export function original() {}\n")],
        &[
            ("changed.mjs", "export function edited() {}\n"),
            ("untracked.mjs", "export function added() {}\n"),
        ],
    )
    .await?;
    assert_eq!(
        fs::read_to_string(fixture.main.join(".rift/.gitignore"))?,
        "*\n",
        "the state folder leaves out everything below it"
    );
    let functions = async || -> TestResult<Vec<String>> {
        let request = tool_request("search", &json!({"query": FUNCTIONS, "context": CONTEXT}));
        let answer = call_retrying_acceptance(&fixture.agent_client, request).await?;
        crate::workspace_client::query::rows(&answer)?
            .iter()
            .map(|row| crate::workspace_client::query::iri(row, "symbol").map(str::to_owned))
            .collect()
    };
    assert_eq!(
        functions().await?,
        [
            "rift://symbol/javascript/changed#edited",
            ENTRY,
            FINISH,
            MIDDLE,
            "rift://symbol/javascript/untracked#added",
        ]
    );

    fs::write(
        fixture.agent.join("changed.mjs"),
        "export function edited_again() {}\n",
    )?;
    fs::write(
        fixture.agent.join("untracked_too.mjs"),
        "export function added_later() {}\n",
    )?;
    assert_eq!(
        functions().await?,
        [
            "rift://symbol/javascript/changed#edited_again",
            ENTRY,
            FINISH,
            MIDDLE,
            "rift://symbol/javascript/untracked#added",
            "rift://symbol/javascript/untracked_too#added_later",
        ]
    );
    fixture.stop().await
}

/// Four crates, each with a root and 99 modules. Each module calls the same module in
/// the preceding crate; each root calls all its modules. The graph records those calls
/// independently of the index, so the resolution bound cannot grow with invalidation.
fn cost_repository(root: &Path) -> TestResult<BTreeMap<ProjectPath, BTreeSet<ProjectPath>>> {
    let mut graph = BTreeMap::new();
    fs::create_dir(root)?;
    init(root);
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['crate0', 'crate1', 'crate2', 'crate3']\nresolver = '2'\n",
    )?;
    for package in 0..4 {
        let directory = root.join(format!("crate{package}"));
        fs::create_dir_all(directory.join("src"))?;
        let mut manifest = format!(
            "[package]\nname = 'example_project_{package}'\nversion = '0.1.0'\nedition = '2021'\n"
        );
        if package > 0 {
            let previous = package - 1;
            write!(
                manifest,
                "[dependencies]\nexample_project_{previous} = {{ path = '../crate{previous}' }}\n"
            )?;
        }
        fs::write(directory.join("Cargo.toml"), manifest)?;
        let library = ProjectPath::new(format!("crate{package}/src/lib.rs"))?;
        let mut modules = BTreeSet::new();
        let mut source = String::new();
        let mut calls = String::from("pub fn entry() -> usize {\n    0\n");
        for module in 0..99 {
            let path = ProjectPath::new(format!("crate{package}/src/m{module}.rs"))?;
            writeln!(source, "pub mod m{module};")?;
            writeln!(calls, "    + m{module}::entry()")?;
            modules.insert(path.clone());
            let (body, targets) = if package == 0 {
                (module.to_string(), BTreeSet::new())
            } else {
                let previous = package - 1;
                (
                    format!("example_project_{previous}::m{module}::entry()"),
                    BTreeSet::from([ProjectPath::new(format!(
                        "crate{previous}/src/m{module}.rs"
                    ))?]),
                )
            };
            fs::write(root.join(path.as_str()), cost_source(&body))?;
            graph.insert(path, targets);
        }
        source.push_str(&calls);
        source.push_str("}\n");
        fs::write(root.join(library.as_str()), source)?;
        graph.insert(library, modules);
    }
    commit_settled(root, "add source files", cost_paths(&graph));
    Ok(graph)
}

fn cost_paths(graph: &BTreeMap<ProjectPath, BTreeSet<ProjectPath>>) -> Vec<PathBuf> {
    graph
        .keys()
        .map(|path| PathBuf::from(path.as_str()))
        .chain(std::iter::once(PathBuf::from("Cargo.toml")))
        .chain((0..4).map(|package| PathBuf::from(format!("crate{package}/Cargo.toml"))))
        .collect()
}

fn cost_source(body: &str) -> String {
    format!("pub fn entry() -> usize {{ value() }}\nfn value() -> usize {{ {body} }}\n")
}

fn cost_worktree(main: &Path, root: &Path, paths: &[PathBuf]) -> TestResult<BTreeSet<ProjectPath>> {
    git(
        main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            root.to_str().ok_or("worktree path is UTF-8")?,
            "HEAD",
        ],
    );
    let settled = SystemTime::now() - Duration::from_secs(60);
    for path in paths {
        fs::File::options()
            .write(true)
            .open(root.join(path))?
            .set_modified(settled)?;
    }
    git(root, &["update-index", "--refresh"]);
    let mut changed = BTreeSet::new();
    for module in 0..9 {
        let path = ProjectPath::new(format!("crate0/src/m{module}.rs"))?;
        fs::write(
            root.join(path.as_str()),
            cost_source("crate::m97::entry() + 1"),
        )?;
        changed.insert(path);
    }
    let library = ProjectPath::new("crate3/src/lib.rs")?;
    let source = fs::read_to_string(root.join(library.as_str()))?
        .replace("pub mod m98;", "pub mod added;")
        .replace("m98::entry()", "added::entry()");
    fs::write(root.join(library.as_str()), source)?;
    changed.insert(library);
    let added = ProjectPath::new("crate3/src/added.rs")?;
    fs::write(
        root.join(added.as_str()),
        cost_source("example_project_2::m97::entry()"),
    )?;
    changed.insert(added);
    let deleted = ProjectPath::new("crate3/src/m98.rs")?;
    fs::remove_file(root.join(deleted.as_str()))?;
    changed.insert(deleted);
    Ok(changed)
}

/// With no base offered, the same preparation builds the whole tree.
fn cost_build(root: &Path, base: Option<WorkspaceBase>) -> TestResult<WorkspaceIndex> {
    let mut preparation = WorkspaceIndexPreparation::new(
        root,
        WorkspaceIndexLimits::default(),
        &TextFileInclusion::default(),
        &LanguageFileSelections::default(),
    )?;
    if let Some(base) = base {
        assert!(preparation.overlay_on(base));
    }
    let total = preparation.discover(&SourceVisibility::default(), &|| false)?;
    Ok(preparation.advance_to(total, &|| false)?)
}

/// Files resolved, the graph bound for them and the files each resolution pass recomputed.
type WorktreeCost = (usize, usize, Vec<usize>);

fn cost_edges(index: &WorkspaceIndex) -> Vec<String> {
    let mut rows = index
        .static_uses()
        .map(|row| format!("{row:?}"))
        .collect::<Vec<_>>();
    rows.sort();
    rows
}

/// Builds one worktree over `base`, checks its parse, memory and edge bounds, and returns
/// the files it resolved, the graph bound for them and each resolution pass.
fn cost_worktree_build(
    root: &Path,
    base: &Arc<WorkspaceIndex>,
    affected: &BTreeSet<ProjectPath>,
    expected: &[String],
) -> TestResult<(WorkspaceIndex, WorktreeCost)> {
    let (_recorder, mut drain) = ScopedRecorder::builder()
        .capture("rift_analysis=info")
        .install()?;
    let index = cost_build(root, Some(WorkspaceBase::new(Some(7), Arc::clone(base))))?;
    let passes = drain
        .queued_records()
        .into_iter()
        .filter(|record| record.operation() == "analysis.static_replay")
        .map(|record| -> TestResult<usize> {
            let fields: Value = serde_json::from_str(record.fields())?;
            Ok(fields["recomputed_files"]
                .as_str()
                .ok_or("resolved file count")?
                .parse()?)
        })
        .collect::<TestResult<Vec<_>>>()?;
    assert!(
        !passes.is_empty(),
        "worktree build records its static resolution"
    );
    let resolved = passes.iter().sum::<usize>();
    assert_eq!(index.file_count(), base.file_count());
    let parsed = index.file_count() - index.sources_shared_with(base);
    assert_eq!(parsed, 11, "only the changed and added files are parsed");
    let invalidated = index.invalidated().ok_or("worktree stays an overlay")?;
    assert!(
        invalidated.is_subset(affected),
        "resolved outside the changed files and their dependents: {:?}",
        invalidated.difference(affected).collect::<Vec<_>>()
    );
    let bound = affected
        .iter()
        .filter(|path| index.file(path).is_some())
        .count();
    assert!(
        index.owned_bytes() * 10 <= base.owned_bytes(),
        "worktree owns {} bytes, main owns {} bytes",
        index.owned_bytes(),
        base.owned_bytes()
    );
    assert_eq!(cost_edges(&index), expected, "edges equal the whole build");
    let held = index.base().ok_or("worktree holds main's base")?;
    assert_eq!(held.generation(), Some(7));
    assert!(Arc::ptr_eq(held.index(), base));
    eprintln!(
        "{}: parsed={parsed}, resolved={resolved}/{bound}, passes={passes:?}, owned_bytes={}/{}",
        root.display(),
        index.owned_bytes(),
        base.owned_bytes()
    );
    Ok((index, (resolved, bound, passes)))
}

#[test]
fn worktree_cost_is_bounded_by_its_delta() -> TestResult {
    let directory = tempfile::tempdir()?;
    let main = directory.path().join("example-project");
    let graph = cost_repository(&main)?;
    let paths = cost_paths(&graph);
    assert_eq!(graph.len(), 400);
    let base = Arc::new(cost_build(&main, None)?);
    assert_eq!(base.file_count(), 405, "400 Rust files and five manifests");
    let calls = base
        .static_uses()
        .filter(|row| row.kind == rift_protocol::read::EdgeKind::Calls)
        .filter_map(|row| {
            let source = row.source.unit().key().as_str();
            let target = row.target_source?.unit().key().as_str();
            (source != target).then(|| (source.to_owned(), target.to_owned()))
        })
        .collect::<BTreeSet<_>>();
    let generated = graph
        .iter()
        .flat_map(|(source, targets)| {
            targets
                .iter()
                .map(move |target| (source.as_str().to_owned(), target.as_str().to_owned()))
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        calls, generated,
        "the generated calls resolve across crates"
    );
    let agent = directory.path().join("agent-a");
    let changed = cost_worktree(&main, &agent, &paths)?;
    assert_eq!(changed.len(), 12, "10 changed, one added, one deleted");
    let second = directory.path().join("codex-1");
    assert_eq!(cost_worktree(&main, &second, &paths)?, changed);

    let mut affected = changed;
    loop {
        let previous = affected.len();
        for (caller, targets) in &graph {
            if !targets.is_disjoint(&affected) {
                affected.insert(caller.clone());
            }
        }
        if affected.len() == previous {
            break;
        }
    }
    let whole = cost_build(&agent, None)?;
    let expected = cost_edges(&whole);
    assert!(!expected.is_empty(), "the generated tree has edges");
    let mut builds = Vec::new();
    let mut costs = Vec::new();
    for root in [&agent, &second] {
        let (index, cost) = cost_worktree_build(root, &base, &affected, &expected)?;
        costs.push(cost);
        builds.push(index);
    }
    assert!(Arc::ptr_eq(
        builds[0].base().ok_or("agent-a base")?.index(),
        builds[1].base().ok_or("codex-1 base")?.index()
    ));
    for (resolved, bound, passes) in costs {
        assert!(
            resolved <= bound,
            "resolved {resolved}, graph bound {bound}: passes {passes:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn each_linked_edit_and_its_search_finish_within_one_second() -> TestResult {
    let fixture = Fixture::serve().await?;
    for name in ["first", "second", "third"] {
        let query = format!(
            "ASK {{ ?s a :Symbol; :name '{name}'; :calls ?target. ?target :name 'middle' }}"
        );
        let text = SHARED_TEXT.replace("entry()", &format!("{name}()"));
        fs::write(fixture.agent.join(SHARED_PATH), text)?;
        let started = std::time::Instant::now();
        let answer = fixture.answer("search", json!({"query": query})).await?;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{name} took {:?}",
            started.elapsed()
        );
        assert_eq!(answer["answer"]["value"], true, "{answer}");
    }
    fixture.stop().await
}

#[tokio::test]
async fn a_worktree_edit_under_a_decomposed_name_keeps_its_source_address() -> TestResult {
    let stored = "cafe\u{301}.mjs";
    let first = "export function accent() { return 1; }\n";
    let fixture = Fixture::serve_files(&[], &[(stored, first)]).await?;
    let query = "SELECT ?unit ?source { ?symbol a :Symbol; :kind 'function' . ?element a :SyntaxElement; :of ?symbol; :index 0; :source ?source; :range [ :unit ?unit ] }";
    for expected in [first, "export function accent() { return 123; }\n"] {
        if expected != first {
            fs::write(fixture.agent.join(stored), expected)?;
        }
        let answer = call_retrying_acceptance(
            &fixture.agent_client,
            tool_request("search", &json!({"query": query, "context": CONTEXT})),
        )
        .await?;
        let mut found = false;
        for row in crate::workspace_client::query::rows(&answer)? {
            let uri = crate::workspace_client::query::iri(row, "unit")?;
            let address = SourceAddress::parse(uri)?;
            if matches!(address.target(), SourceTarget::Path(path) if path == "caf\u{e9}.mjs") {
                let source = crate::workspace_client::query::literal(row, "source")?;
                assert!(
                    source.contains(if expected == first {
                        "return 1;"
                    } else {
                        "return 123;"
                    }),
                    "{row}"
                );
                let read = fixture
                    .agent_client
                    .read_resource(ReadResourceRequestParams::new(uri))
                    .await?;
                let [ResourceContents::TextResourceContents { text, .. }] =
                    read.contents.as_slice()
                else {
                    return Err(format!("one source text: {read:?}").into());
                };
                assert_eq!(text, expected);
                found = true;
            }
        }
        assert!(found, "{answer}");
    }
    fixture.stop().await
}
