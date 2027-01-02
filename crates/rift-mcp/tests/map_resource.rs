//! `rift://map` end to end: the workspace orientation snapshot an agent reads to get its
//! bearings.
//!
//! The server routes a resource read by its URI family, so a suite that called the map
//! handler directly would leave that routing unproven. This one drives a live rmcp client,
//! the way an agent does.

use crate::hermetic_search;
use crate::workspace_client;

use rmcp::model::{ErrorCode, ReadResourceRequestParams};
use serde_json::{Value, json};
use workspace_client::{
    TestResult, resource_json, resource_text, served_prepared_workspace, served_relative_workspace,
    served_workspace,
};

/// Reads one resource URI through the client and returns its JSON body.
async fn resource_body(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    uri: &str,
) -> TestResult<Value> {
    let answer = client
        .read_resource(ReadResourceRequestParams::new(uri.to_owned()))
        .await?;
    resource_json(&answer, uri)
}

#[tokio::test]
async fn the_map_counts_the_served_index_with_a_noncanonical_root() -> TestResult {
    let (_directory, client, server) =
        served_prepared_workspace(&[("lib.rs", "pub fn beacon() {}\n")], None, |workspace| {
            rift_history::fixture::init(workspace);
            rift_history::fixture::commit_all(workspace, "add source");
        })
        .await?;
    let answer = client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await?;
    let text = resource_text(&answer, "rift://map")?;
    assert!(text.contains("worktrees (1/1 indexed):\n"), "{text}");
    assert_eq!(
        resource_json(&answer, "rift://map")?["worktrees"][0]["state"]["state"],
        "indexed"
    );
    client.cancel().await?;
    server.await?;
    Ok(())
}

#[tokio::test]
async fn the_map_counts_the_served_index_with_a_relative_root() -> TestResult {
    let (directory, client, server) =
        served_relative_workspace(&[("lib.rs", "pub fn beacon() {}\n")], None).await?;
    rift_history::fixture::init(directory.path());
    rift_history::fixture::commit_all(directory.path(), "add source");
    let answer = client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await?;
    let text = resource_text(&answer, "rift://map")?;
    assert!(text.contains("worktrees (1/1 indexed):\n"), "{text}");
    assert_eq!(
        resource_json(&answer, "rift://map")?["worktrees"][0]["state"]["state"],
        "indexed"
    );
    client.cancel().await?;
    server.await?;
    Ok(())
}

/// More worktrees than `server.workspaces` keeps: the header counts the newest, the older
/// rows are marked, and the note names the command that indexes it.
#[tokio::test]
async fn the_map_marks_worktrees_beyond_the_limit_and_notes_the_command() -> TestResult {
    use std::time::Duration;

    use rift_history::fixture::{commit_all, git, init};
    use rift_mcp::{BuildCheckout, TokenCheck, serve_repository_elected};
    use rmcp::ServiceExt as _;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use tokio_util::sync::CancellationToken;

    let directory = tempfile::tempdir()?;
    let main = directory.path().join("example-project");
    std::fs::create_dir(&main)?;
    init(&main);
    std::fs::write(main.join("lib.rs"), "pub fn beacon() {}\n")?;
    configure_repository_with(&main, "workspaces = 2\n")?;
    commit_all(&main, "add source");
    for name in ["agent-a", "codex-1", "release-2"] {
        let folder = directory.path().join(name);
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                folder.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        // Creation times differ, so the newest-first order is fixed.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let main = std::fs::canonicalize(main)?;
    let serving = rift_mcp::repository::repository_serving(&main).ok_or("fixture repository")?;
    let shutdown = CancellationToken::new();
    let server = serve_repository_elected(
        serving,
        shutdown.clone(),
        rift_index::WorkspaceIndexLimits::default(),
        TokenCheck::Skipped,
        BuildCheckout::Unversioned,
    )
    .await?;
    let config = StreamableHttpClientTransportConfig::with_uri(format!(
        "http://127.0.0.1:{}/api/mcp",
        server.port(),
    ));
    let client = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
    workspace_client::await_worktree_ready(&client, "worktree=.").await?;
    let answer = client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await?;
    let text = resource_text(&answer, "rift://map")?;
    let body = resource_json(&answer, "rift://map")?;
    assert_eq!(body["worktree_limit"], 2, "{body}");
    assert!(text.contains(", the 2 newest):\n"), "{text}");
    let names = body["worktrees"]
        .as_array()
        .ok_or("map worktrees")?
        .iter()
        .map(|row| row["context"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "worktree=.",
            "worktree=release-2",
            "worktree=codex-1",
            "worktree=agent-a"
        ],
        "{body}"
    );
    let starred = text
        .lines()
        .filter(|line| line.ends_with("| not indexed *"))
        .collect::<Vec<_>>();
    assert_eq!(starred.len(), 2, "{text}");
    assert!(starred[0].contains("worktree=codex-1"), "{text}");
    assert!(starred[1].contains("worktree=agent-a"), "{text}");
    assert!(
        text.contains(
            "\n* These worktrees weren't changed or read as recently as the 2 newest,\n  the number server.workspaces sets in rift.toml.\n  Read them directly to trigger indexing, or run this command:\n  rift index sync --worktree=codex-1"
        ),
        "{text}"
    );
    client.cancel().await?;
    shutdown.cancel();
    let (guard, _, stopped) = server.stopped(Duration::from_secs(10)).await;
    stopped?;
    drop(guard);
    Ok(())
}

/// Git rows follow the worktrees' current state and the indexes held by one repository
/// server, including a worktree no request has indexed yet.
#[tokio::test]
async fn the_map_lists_three_worktrees_and_counts_the_served_indexes() -> TestResult {
    use std::time::Duration;

    use rift_history::fixture::{commit_all, git, init};
    use rift_mcp::{BuildCheckout, TokenCheck, serve_repository_elected};
    use rmcp::ServiceExt as _;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use tokio_util::sync::CancellationToken;

    let directory = tempfile::tempdir()?;
    let main = directory.path().join("example-project");
    std::fs::create_dir(&main)?;
    init(&main);
    std::fs::write(main.join("lib.rs"), "pub fn beacon() {}\n")?;
    configure_repository(&main)?;
    commit_all(&main, "add source");
    let agent = directory.path().join("agent-a");
    let codex = directory.path().join("codex-1");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/toml-errors",
            agent.to_str().ok_or("temporary path is UTF-8")?,
            "HEAD",
        ],
    );
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            codex.to_str().ok_or("temporary path is UTF-8")?,
            "HEAD",
        ],
    );
    let main = std::fs::canonicalize(main)?;
    let agent = std::fs::canonicalize(agent)?;
    let codex = std::fs::canonicalize(codex)?;
    let head = rift_history::Repository::open(&main)?
        .resolve("HEAD")?
        .commit_id();
    let serving = rift_mcp::repository::repository_serving(&main).ok_or("fixture repository")?;
    let shutdown = CancellationToken::new();
    let server = serve_repository_elected(
        serving,
        shutdown.clone(),
        rift_index::WorkspaceIndexLimits::default(),
        TokenCheck::Skipped,
        BuildCheckout::Unversioned,
    )
    .await?;
    let config = StreamableHttpClientTransportConfig::with_uri(format!(
        "http://127.0.0.1:{}/api/mcp",
        server.port(),
    ));
    let client = ().serve(StreamableHttpClientTransport::from_config(config.clone())).await?;
    workspace_client::await_worktree_ready(&client, "worktree=.").await?;
    let first = client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await?;
    assert!(resource_text(&first, "rift://map")?.contains("/3 indexed):\n"));

    let mut agent_config = config;
    agent_config.custom_headers.insert(
        reqwest::header::HeaderName::from_static("x-rift-workspace-root"),
        reqwest::header::HeaderValue::from_str(agent.to_str().ok_or("temporary path is UTF-8")?)?,
    );
    let agent_client = ().serve(StreamableHttpClientTransport::from_config(agent_config)).await?;
    workspace_client::await_worktree_ready(&agent_client, "worktree=agent-a").await?;
    let answer = client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await?;
    let text = resource_text(&answer, "rift://map")?;
    let body = resource_json(&answer, "rift://map")?;
    assert!(text.contains("/3 indexed):\n"), "{text}");
    assert_worktree_rows(&body, text, &main, &agent, &codex, &head)?;

    // A linked worktree reads the same repository state as the main worktree.
    let linked = agent_client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await?;
    let places = |value: &Value| {
        value["worktrees"].as_array().map(|rows| {
            rows.iter()
                .map(|row| row["context"].clone())
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(
        places(&resource_json(&linked, "rift://map")?),
        places(&body)
    );
    agent_client.cancel().await?;
    client.cancel().await?;
    shutdown.cancel();
    let (guard, _, stopped) = server.stopped(Duration::from_secs(10)).await;
    stopped?;
    drop(guard);
    Ok(())
}

/// A reader that asks for text gets the text alone, and the query in that text counts the
/// usages of a symbol the text does not name. Any other reader gets text and JSON.
#[tokio::test]
async fn a_text_read_of_the_map_carries_no_json_and_a_query_that_runs() -> TestResult {
    use std::fmt::Write as _;
    use std::time::Duration;

    use rift_mcp::{BuildCheckout, TokenCheck, serve_repository_elected};
    use rmcp::ServiceExt as _;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use tokio_util::sync::CancellationToken;

    let directory = tempfile::tempdir()?;
    let main = std::fs::canonicalize(directory.path())?;
    let (mut declared, mut called) = (String::new(), String::new());
    for number in 0..21 {
        writeln!(declared, "pub fn used_{number:02}() {{}}")?;
        writeln!(called, "    used_{number:02}();")?;
    }
    rift_history::fixture::init(&main);
    std::fs::write(
        main.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n",
    )?;
    std::fs::write(
        main.join("lib.rs"),
        format!("{declared}pub fn run() {{\n{called}}}\n"),
    )?;
    configure_repository(&main)?;
    rift_history::fixture::commit_all(&main, "add source");
    let serving = rift_mcp::repository::repository_serving(&main).ok_or("fixture repository")?;
    let shutdown = CancellationToken::new();
    let server = serve_repository_elected(
        serving,
        shutdown.clone(),
        rift_index::WorkspaceIndexLimits::default(),
        TokenCheck::Skipped,
        BuildCheckout::Unversioned,
    )
    .await?;
    // Let the background worker finish recording the map's worktree state before any
    // request can race it. On Windows only the on-demand workspace build runs.
    #[cfg(not(windows))]
    crate::worktree_indexing::await_recorded_index(&main).await?;

    let config = StreamableHttpClientTransportConfig::with_uri(format!(
        "http://127.0.0.1:{}/api/mcp",
        server.port(),
    ));
    let mut text_config = config.clone();
    text_config.custom_headers.insert(
        reqwest::header::HeaderName::from_static("x-rift-output"),
        reqwest::header::HeaderValue::from_static("text"),
    );
    let client = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
    let text_client = ().serve(StreamableHttpClientTransport::from_config(text_config)).await?;
    workspace_client::await_workspace_ready(&client).await?;

    let full = client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await?;
    assert_eq!(full.contents.len(), 2, "{:?}", full.contents);
    let full_text = resource_text(&full, "rift://map")?;
    let body = resource_json(&full, "rift://map")?;

    let answer = text_client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await?;
    assert_eq!(answer.contents.len(), 1, "{:?}", answer.contents);
    let text = resource_text(&answer, "rift://map")?;
    assert!(text.contains("\t20 of 21 used symbols."), "{text}");
    assert!(!text.contains("JSON"), "{text}");

    let hubs = body["hubs"].as_array().ok_or("ranked symbols")?;
    assert_map_ranking(hubs, text, full_text)?;
    assert_eq!(body["referenced_symbols"], 21);
    let next = body["pagination"]["next"].as_str().ok_or("next page")?;
    assert_eq!(next, "rift://map?page=2");
    let rest = resource_body(&client, next).await?;
    assert_eq!(rest["revision"], body["revision"]);
    assert_eq!(rest["pagination"]["page"], 2);
    assert_eq!(rest["pagination"]["pages"], 2);
    let more = rest["hubs"].as_array().ok_or("remaining symbols")?;
    assert_eq!(body["pagination"]["total"], hubs.len() + more.len());
    assert_eq!(rest["pagination"]["total"], body["pagination"]["total"]);
    assert!(more.iter().any(|hub| hub["references"] == 0));
    let unnamed = more[0]["symbol"].as_str().ok_or("ranked symbol")?;
    assert_eq!(unnamed, "rift://symbol/rust/fixture#used_20");
    assert!(!text.contains(unnamed), "{text}");
    let query = text
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("SELECT "))
        .ok_or("a query in the text")?
        .replace("symbol-address", unnamed);
    let request = workspace_client::tool_request("search", &json!({ "query": query }));
    let counted = workspace_client::call_retrying_acceptance(&text_client, request).await?;
    let [row] = workspace_client::query::rows(&counted)? else {
        return Err(format!("expected one count: {counted}").into());
    };
    assert_eq!(workspace_client::query::literal(row, "n")?, "1");

    text_client.cancel().await?;
    client.cancel().await?;
    shutdown.cancel();
    let (guard, _, stopped) = server.stopped(Duration::from_secs(10)).await;
    stopped?;
    drop(guard);
    Ok(())
}

fn assert_map_ranking(hubs: &[Value], text: &str, full_text: &str) -> TestResult {
    assert_eq!(hubs.len(), 20);
    for rendered in [text, full_text] {
        let mut lines = rendered
            .split_once("most referenced:\n")
            .ok_or("ranking")?
            .1
            .lines();
        for hub in hubs {
            let symbol = hub["symbol"].as_str().ok_or("ranked symbol")?;
            assert_eq!(hub["references"], 1);
            assert_eq!(
                lines.next().ok_or("ranked line")?.trim(),
                format!("{symbol} | 1 reference")
            );
        }
    }
    assert_eq!(full_text, text);
    Ok(())
}

fn configure_repository(main: &std::path::Path) -> TestResult {
    configure_repository_with(main, "")
}

/// Writes the hermetic configuration with `workspaces` worktrees kept, or the default.
fn configure_repository_with(main: &std::path::Path, extra: &str) -> TestResult {
    let port = crate::serving_port::assigned_port()?;
    std::fs::write(
        main.join("rift.toml"),
        format!(
            "{}[server]\nport = {port}\n{extra}",
            hermetic_search::HERMETIC_TABLES
        ),
    )?;
    crate::global_api::configure_empty(main)?;
    Ok(())
}

fn assert_worktree_rows(
    body: &Value,
    text: &str,
    main: &std::path::Path,
    agent: &std::path::Path,
    codex: &std::path::Path,
    head: &str,
) -> TestResult {
    let expected = [
        (".", main, Some("main")),
        ("codex-1", codex, None),
        ("agent-a", agent, Some("feat/toml-errors")),
    ];
    let rows = body["worktrees"].as_array().ok_or("map worktrees")?;
    assert_eq!(rows.len(), 3, "{body}");
    let folder_width = [main, agent, codex]
        .map(|folder| {
            let folder = rift_core::without_verbatim_prefix(folder);
            folder.display().to_string().chars().count()
        })
        .into_iter()
        .max()
        .unwrap_or(0);
    let mut previous = 0;
    for (row, (name, folder, branch)) in rows.iter().zip(expected) {
        let folder = rift_core::without_verbatim_prefix(folder);
        assert_eq!(row["context"], format!("worktree={name}"), "{row}");
        assert_eq!(row["folder"], folder.display().to_string(), "{row}");
        assert_eq!(row["branch"].as_str(), branch, "{row}");
        assert_eq!(row["head"], head, "{row}");
        let branch = branch.unwrap_or("detached");
        let line = format!(
            "  context: worktree={name:<7} | {:<folder_width$} | {branch:<16} | HEAD {} | ",
            folder.display().to_string(),
            &head[..8],
        );
        let position = text
            .find(&line)
            .ok_or_else(|| format!("missing {line:?}: {text}"))?;
        assert!(position > previous, "worktrees follow main first: {text}");
        previous = position;
    }

    Ok(())
}

/// A map read answers compact text and JSON for the requested URI.
#[tokio::test]
async fn the_map_resource_answers_compact_text_then_json() -> TestResult {
    let (_directory, client, server_task) =
        served_workspace(&[("lib.rs", "pub fn beacon() {}\n")], None).await?;

    let answer = client
        .read_resource(ReadResourceRequestParams::new("rift://map".to_owned()))
        .await?;
    assert_eq!(answer.contents.len(), 2, "{:?}", answer.contents);
    let rmcp::model::ResourceContents::TextResourceContents {
        uri,
        mime_type,
        text,
        ..
    } = &answer.contents[0]
    else {
        return Err("compact map content".into());
    };
    assert_eq!(uri, "rift://map");
    assert_eq!(mime_type.as_deref(), Some("text/plain"));
    assert!(text.contains("\trust: 1 file | 1 symbol\n"), "{text}");
    let body = resource_json(&answer, "rift://map")?;
    assert!(body.is_object(), "{body}");

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

fn assert_single_map_page(body: &Value) {
    let hubs = body["hubs"].as_array().expect("map lists its symbols");
    assert!(!hubs.is_empty());
    assert_eq!(
        body["pagination"],
        serde_json::json!({
            "page": 1, "pages": 1, "total": hubs.len(),
            "max_results": rift_protocol::map::MAP_HUBS_MAX,
        })
    );
}

#[tokio::test]
async fn the_map_resource_answers_revision_languages_modules_and_entry_points() -> TestResult {
    let (_directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"src/lib.rs\"\n",
            ),
            (
                "src/lib.rs",
                "pub fn beacon() {}\nfn main() { beacon(); }\n",
            ),
            ("docs/guide.md", "# Guide\n"),
        ],
        None,
    )
    .await?;

    let body = resource_body(&client, "rift://map").await?;

    assert!(
        body["revision"]
            .as_str()
            .is_some_and(rift_protocol::revision::is_tree_revision),
        "{body:#}"
    );

    let languages = body["languages"]
        .as_array()
        .ok_or("map languages are an array")?;
    let rust = languages
        .iter()
        .find(|language| language["language"] == "rust")
        .ok_or("the rust entry is reported")?;
    assert_eq!(rust["files"], Value::from(1), "{rust}");
    // The library root has its own address alongside beacon and main.
    assert_eq!(rust["symbols"], Value::from(3), "{rust}");
    assert!(
        body["hubs"]
            .as_array()
            .ok_or("map hubs")?
            .iter()
            .any(|hub| { hub["symbol"] == "rift://symbol/rust/probe" && hub["kind"] == "module" }),
        "{body:#}"
    );

    let modules = body["modules"]
        .as_array()
        .ok_or("map modules are an array")?;
    let src = modules
        .iter()
        .find(|module| module["path"] == "src")
        .ok_or("the src module is reported")?;
    assert_eq!(src["files"], Value::from(1), "{src}");
    assert_eq!(src["symbols"], Value::from(3), "{src}");
    assert!(
        modules.iter().all(|module| module["path"] != "src/lib.rs"),
        "modules name directories, not files: {body:#}"
    );

    let main = rift_protocol::identity::SymbolAddress::new(
        &rift_protocol::read::Language::from_identity_segment("rust")?,
        &rift_protocol::identity::SymbolPath::declaration(
            vec!["probe".into()],
            vec!["main".into()],
        ),
    )?
    .as_str()
    .to_owned();
    assert_eq!(body["entry_points"], serde_json::json!([main]), "{body:#}");
    assert_eq!(
        body["docs"],
        serde_json::json!(["docs/guide.md"]),
        "{body:#}"
    );
    assert_single_map_page(&body);

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn page_zero_on_the_map_uri_is_refused() -> TestResult {
    let (_directory, client, server_task) =
        served_workspace(&[("lib.rs", "pub fn beacon() {}\n")], None).await?;

    let error = client
        .read_resource(ReadResourceRequestParams::new(
            "rift://map?page=0".to_owned(),
        ))
        .await
        .expect_err("map pages start at one");
    assert!(error.to_string().contains("rift://map?page=0"), "{error}");

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A lockfile pinning `serde` beside a manifest declaring it, which the static dependency
/// context reads as one exact package.
const LOCK_WITH_SERDE: &str = "\
# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = \"probe\"
version = \"0.1.0\"
dependencies = [
 \"serde\",
]

[[package]]
name = \"serde\"
version = \"1.0.228\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
checksum = \"9a8e94ea7f378bd32cbbd37198a4a91436180c5bb472411e48b5ec2e2124ae9e\"
";

/// The same lockfile after a second direct dependency was pinned. The manifest still names
/// only `serde`, and the static dependency context lists both pinned packages.
const LOCK_WITH_SERDE_AND_ITOA: &str = "\
# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = \"itoa\"
version = \"1.0.15\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
checksum = \"4a5f13b858c8d314ee3e8f639011f7ccefe71f97f96e50151fb991f267928e2c\"

[[package]]
name = \"probe\"
version = \"0.1.0\"
dependencies = [
 \"itoa\",
 \"serde\",
]

[[package]]
name = \"serde\"
version = \"1.0.228\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
checksum = \"9a8e94ea7f378bd32cbbd37198a4a91436180c5bb472411e48b5ec2e2124ae9e\"
";

/// `packages` lists what the static dependency context reports, and follows the
/// lockfile: rewriting `Cargo.lock` under the server reads the context again on the next
/// publication, which the tool call after the write waits for.
#[tokio::test]
async fn the_map_lists_context_packages_and_follows_the_lockfile() -> TestResult {
    let (directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nserde = \"1.0.228\"\n",
            ),
            ("Cargo.lock", LOCK_WITH_SERDE),
            ("src/lib.rs", "pub fn beacon() {}\n"),
        ],
        None,
    )
    .await?;

    let body = resource_body(&client, "rift://map").await?;
    assert_eq!(
        body["packages"],
        serde_json::json!([
            {
                "manager": "cargo",
                "name": "serde",
                "registry": "crates.io",
                "kind": "version",
                "version": "1.0.228",
                "file": "Cargo.lock",
                "availability": "canonical"
            },
            {
                "manager": "stdlib",
                "name": "rust",
                "kind": "not_declared",
                "availability": "canonical"
            }
        ]),
        "the Rust source names its standard library beside the lockfile's packages: {body:#}"
    );

    std::fs::write(
        directory.path().join("Cargo.lock"),
        LOCK_WITH_SERDE_AND_ITOA,
    )?;
    // The map itself must wait for the packages of the edited lockfile.
    let body = resource_body(&client, "rift://map").await?;
    let names: Vec<&str> = body["packages"]
        .as_array()
        .ok_or("map packages are an array")?
        .iter()
        .filter(|package| package["availability"] == "canonical")
        .filter_map(|package| package["name"].as_str())
        .collect();
    assert_eq!(
        names,
        ["itoa", "serde", "rust"],
        "map={body:#}; lockfile={:?}",
        std::fs::read_to_string(directory.path().join("Cargo.lock"))?
    );

    client.cancel().await?;
    server_task.abort();
    Ok(())
}

/// The packages of one served workspace and the `packages:` block of its map text.
async fn map_packages(files: &[(&str, &str)]) -> TestResult<(Value, String)> {
    let (_directory, client, server_task) = served_workspace(files, None).await?;
    let answer = client
        .read_resource(ReadResourceRequestParams::new("rift://map".to_owned()))
        .await?;
    let body = resource_json(&answer, "rift://map")?;
    let text = resource_text(&answer, "rift://map")?;
    client.cancel().await?;
    server_task.await?;
    let block = text
        .split("packages:\n")
        .nth(1)
        .ok_or("the map text lists packages")?
        .lines()
        .take_while(|line| line.starts_with('\t'))
        .fold(String::new(), |mut block, line| {
            block.push_str(line);
            block.push('\n');
            block
        });
    Ok((body["packages"].clone(), block))
}

/// Rust row: reads the exact version from `rust-toolchain.toml`.
#[tokio::test]
async fn the_map_reads_the_rust_version_project() -> TestResult {
    let (packages, text) = map_packages(&[
        (
            "Cargo.toml",
            include_str!("fixtures/versions/rust/Cargo.toml"),
        ),
        (
            "rust-toolchain.toml",
            include_str!("fixtures/versions/rust/rust-toolchain.toml"),
        ),
        (
            "src/lib.rs",
            include_str!("fixtures/versions/rust/src/lib.rs"),
        ),
    ])
    .await?;
    assert_eq!(
        packages,
        json!([{
            "manager": "stdlib", "name": "rust", "kind": "version",
            "version": "1.98.0", "file": "rust-toolchain.toml", "availability": "canonical"
        }]),
        "{text}"
    );
    assert_eq!(
        text,
        "\trust (stdlib) | Version: 1.98.0 | rust-toolchain.toml\n"
    );
    Ok(())
}

/// Python row: reads the exact version from `.python-version`.
#[tokio::test]
async fn the_map_reads_the_python_version_project() -> TestResult {
    let (packages, text) = map_packages(&[
        (
            ".python-version",
            include_str!("fixtures/versions/python/.python-version"),
        ),
        ("main.py", include_str!("fixtures/versions/python/main.py")),
    ])
    .await?;
    assert_eq!(
        packages,
        json!([{
            "manager": "stdlib", "name": "python", "kind": "version",
            "version": "3.12.3", "file": ".python-version", "availability": "canonical"
        }]),
        "{text}"
    );
    assert_eq!(
        text,
        "\tpython (stdlib) | Version: 3.12.3 | .python-version\n"
    );
    Ok(())
}

/// Node row: reads the exact version from `.nvmrc`.
#[tokio::test]
async fn the_map_reads_the_node_version_project() -> TestResult {
    let (packages, text) = map_packages(&[
        (".nvmrc", include_str!("fixtures/versions/node/.nvmrc")),
        ("main.js", include_str!("fixtures/versions/node/main.js")),
    ])
    .await?;
    assert_eq!(
        packages,
        json!([
            {"manager": "npm", "name": "typescript", "kind": "not_declared", "availability": "canonical"},
            {"manager": "stdlib", "name": "node", "kind": "version", "version": "22.16.0", "file": ".nvmrc", "availability": "canonical"}
        ]),
        "{text}"
    );
    assert_eq!(
        text,
        "\ttypescript (npm) | Version: not declared\n\
        \tnode (stdlib) | Version: 22.16.0 | .nvmrc\n"
    );
    Ok(())
}

/// TypeScript row: lockfile version `5.9.3` takes precedence over manifest range `~5.9.0`.
#[tokio::test]
async fn the_map_reads_the_typescript_version_project() -> TestResult {
    let (packages, text) = map_packages(&[
        // The explicit registry keeps the npm row canonical for the version assertion.
        (
            ".npmrc",
            include_str!("fixtures/versions/typescript/.npmrc"),
        ),
        (
            "package.json",
            include_str!("fixtures/versions/typescript/package.json"),
        ),
        (
            "package-lock.json",
            include_str!("fixtures/versions/typescript/package-lock.json"),
        ),
        (
            "main.ts",
            include_str!("fixtures/versions/typescript/main.ts"),
        ),
    ])
    .await?;
    assert_eq!(
        packages,
        json!([
            {"manager": "npm", "name": "typescript", "registry": "npmjs.org", "kind": "version", "version": "5.9.3", "file": "package-lock.json", "availability": "canonical"},
            {"manager": "stdlib", "name": "node", "kind": "not_declared", "availability": "canonical"}
        ]),
        "{text}"
    );
    assert_eq!(
        text,
        "\ttypescript (npm) | Version: 5.9.3 | package-lock.json\n\
        \tnode (stdlib) | Version: not declared\n"
    );
    Ok(())
}

/// Java row: reads the Maven release from `pom.xml`.
#[tokio::test]
async fn the_map_reads_the_java_version_project() -> TestResult {
    let (packages, text) = map_packages(&[
        ("pom.xml", include_str!("fixtures/versions/java/pom.xml")),
        (
            "src/main/java/Beacon.java",
            include_str!("fixtures/versions/java/src/main/java/Beacon.java"),
        ),
    ])
    .await?;
    assert_eq!(
        packages,
        json!([{
            "manager": "stdlib", "name": "java", "kind": "version",
            "version": "17", "file": "pom.xml", "availability": "canonical"
        }]),
        "{text}"
    );
    assert_eq!(text, "\tjava (stdlib) | Version: 17 | pom.xml\n");
    Ok(())
}

/// Kotlin row: stdlib `2.0.21` takes precedence over plugin `2.1.0`; `jvmToolchain` sets Java.
#[tokio::test]
async fn the_map_reads_the_kotlin_version_project() -> TestResult {
    let (packages, text) = map_packages(&[
        (
            "build.gradle.kts",
            include_str!("fixtures/versions/kotlin/build.gradle.kts"),
        ),
        (
            "src/main/kotlin/Beacon.kt",
            include_str!("fixtures/versions/kotlin/src/main/kotlin/Beacon.kt"),
        ),
    ])
    .await?;
    assert_eq!(
        packages,
        json!([
            {"manager": "stdlib", "name": "java", "kind": "version", "version": "21", "file": "build.gradle.kts", "availability": "canonical"},
            {"manager": "stdlib", "name": "kotlin", "kind": "version", "version": "2.0.21", "file": "build.gradle.kts", "availability": "canonical"}
        ]),
        "{text}"
    );
    assert_eq!(
        text,
        "\tjava (stdlib) | Version: 21 | build.gradle.kts\n\
        \tkotlin (stdlib) | Version: 2.0.21 | build.gradle.kts\n"
    );
    Ok(())
}

/// A language version names its kind and the file that states it; a library no file
/// declares lists as not declared.
#[tokio::test]
async fn the_map_names_each_language_version_kind_and_its_file() -> TestResult {
    let (packages, text) = map_packages(&[
        (
            "Cargo.toml",
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
             rust-version = \"1.90\"\n\n[dependencies]\nserde = \"^1.0.228\"\n",
        ),
        ("src/lib.rs", "pub fn beacon() {}\n"),
        (
            "package.json",
            "{\"name\": \"probe\", \"devDependencies\": {\"typescript\": \"~5.9\"}}\n",
        ),
        ("web/main.ts", "export function beacon(): void {}\n"),
    ])
    .await?;
    assert_eq!(
        packages,
        json!([
            {
                "manager": "cargo",
                "name": "serde",
                "registry": "crates.io",
                "kind": "requirement",
                "version": "^1.0.228",
                "file": "Cargo.toml",
                "availability": "canonical"
            },
            {
                "manager": "npm",
                "name": "typescript",
                "kind": "requirement",
                "version": "~5.9",
                "file": "package.json",
                "availability": "registry_unresolved"
            },
            {
                "manager": "stdlib",
                "name": "node",
                "kind": "not_declared",
                "availability": "canonical"
            },
            {
                "manager": "stdlib",
                "name": "rust",
                "kind": "minimum",
                "version": "1.90",
                "file": "Cargo.toml",
                "availability": "canonical"
            }
        ]),
        "{text}"
    );
    assert_eq!(
        text,
        "\tserde (cargo) | Version requirement: ^1.0.228 | Cargo.toml\n\
         \ttypescript (npm | registry_unresolved) | Version requirement: ~5.9 | package.json\n\
         \tnode (stdlib) | Version: not declared\n\
         \trust (stdlib) | Minimum version: 1.90 | Cargo.toml\n"
    );

    let (packages, text) = map_packages(&[
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        ("src/lib.rs", "pub fn beacon() {}\n"),
    ])
    .await?;
    assert_eq!(
        packages,
        json!([{
            "manager": "stdlib",
            "name": "rust",
            "kind": "channel",
            "version": "stable",
            "file": "rust-toolchain.toml",
            "availability": "canonical"
        }]),
        "{text}"
    );
    assert_eq!(
        text,
        "\trust (stdlib) | Channel: stable | rust-toolchain.toml\n"
    );

    let (packages, text) = map_packages(&[
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.98.1\"\n"),
        ("src/lib.rs", "pub fn beacon() {}\n"),
    ])
    .await?;
    assert_eq!(packages[0]["kind"], "version", "{packages}");
    assert_eq!(
        text,
        "\trust (stdlib) | Version: 1.98.1 | rust-toolchain.toml\n"
    );
    Ok(())
}

/// A Python version names the pin file or manifest that states it, and a range every
/// release admits lists as not declared.
#[tokio::test]
async fn the_map_names_python_pins_and_lists_the_range_every_release_admits_as_not_declared()
-> TestResult {
    let (_, text) = map_packages(&[
        (".python-version", "3.12.3\n"),
        ("probe.py", "def beacon():\n    pass\n"),
    ])
    .await?;
    assert_eq!(
        text,
        "\tpython (stdlib) | Version: 3.12.3 | .python-version\n"
    );

    let (_, text) = map_packages(&[
        (".python-version", "pypy@3.10\n"),
        ("probe.py", "def beacon():\n    pass\n"),
    ])
    .await?;
    assert_eq!(
        text,
        "\tpython (stdlib) | Channel: pypy@3.10 | .python-version\n"
    );

    let (_, text) = map_packages(&[
        (
            "pyproject.toml",
            "[project]\nname = \"probe\"\nversion = \"0.1.0\"\nrequires-python = \">=3.11\"\n",
        ),
        ("probe.py", "def beacon():\n    pass\n"),
    ])
    .await?;
    assert_eq!(
        text,
        "\tpython (stdlib) | Version requirement: >=3.11 | pyproject.toml\n"
    );

    let (packages, text) = map_packages(&[
        (
            "package.json",
            "{\"name\": \"probe\", \"engines\": {\"node\": \">=0\"}}\n",
        ),
        ("web/main.js", "export function beacon() {}\n"),
    ])
    .await?;
    assert_eq!(
        packages,
        json!([
            {
                "manager": "npm",
                "name": "typescript",
                "kind": "not_declared",
                "availability": "canonical"
            },
            {
                "manager": "stdlib",
                "name": "node",
                "kind": "not_declared",
                "availability": "canonical"
            }
        ]),
        "{text}"
    );
    assert_eq!(
        text,
        "\ttypescript (npm) | Version: not declared\n\
         \tnode (stdlib) | Version: not declared\n"
    );
    Ok(())
}

#[tokio::test]
async fn only_map_is_listed_and_previous_workspace_uris_are_refused() -> TestResult {
    let (_directory, client, server_task) =
        served_workspace(&[("lib.rs", "pub fn beacon() {}\n")], None).await?;
    let listed = client.list_all_resources().await?;
    assert_eq!(
        listed
            .iter()
            .map(|resource| resource.uri.as_str())
            .collect::<Vec<_>>(),
        ["rift://map"]
    );
    let templates = client.list_all_resource_templates().await?;
    assert_eq!(templates.len(), 1);
    assert_eq!(
        templates[0].uri_template,
        "rift://source?namespace={namespace}&path={path}"
    );
    assert_eq!(templates[0].name, "source");

    for uri in [
        "rift://workspace",
        "rift://workspace?page=2&max_results=10",
        "rift://workspace/local@docs",
    ] {
        let refused = client
            .read_resource(ReadResourceRequestParams::new(uri))
            .await
            .expect_err("unpublished URI");
        let rmcp::ServiceError::McpError(error) = refused else {
            return Err(format!("{uri}: expected MCP error: {refused:?}").into());
        };
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS, "{uri}");
    }
    let long = format!("rift://workspace/{}", "a".repeat(100_000));
    let refused = client
        .read_resource(ReadResourceRequestParams::new(long.clone()))
        .await
        .expect_err("unpublished URI");
    let rmcp::ServiceError::McpError(error) = refused else {
        return Err(format!("expected MCP error: {refused:?}").into());
    };
    assert_eq!(
        error.message,
        format!("no resource is published at \"{}...\"", &long[..200])
    );

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn map_answers_both_formats_with_totals_and_effective_settings() -> TestResult {
    let configuration = "[languages.rust]\ninclude = [\"src/**/*.rs\"]\nexclude = [\"src/generated/**\"]\n\
        [languages.rust.lsp]\ncommand = \"rust-analyzer\"\n";
    let (_directory, client, server_task) = served_workspace(
        &[
            ("src/lib.rs", "pub fn beacon() {}\n"),
            ("src/generated/skip.rs", "pub fn ignored() {}\n"),
            ("notes.txt", "beacon\n"),
        ],
        Some(configuration.to_owned()),
    )
    .await?;

    let uri = "rift://map";
    let answer = client
        .read_resource(ReadResourceRequestParams::new(uri))
        .await?;
    assert_eq!(answer.contents.len(), 2);
    let compact = resource_text(&answer, uri)?;
    let body = resource_json(&answer, uri)?;

    assert!(
        body["revision"]
            .as_str()
            .is_some_and(rift_protocol::revision::is_tree_revision)
    );
    let languages = body["languages"]
        .as_array()
        .ok_or("map reports indexed and unused languages")?;
    let indexed = |value: &Value| {
        value["files"].as_u64().is_some_and(|count| count > 0)
            || value["symbols"].as_u64().is_some_and(|count| count > 0)
    };
    let order = |value: &Value| (!indexed(value), value["language"].to_string());
    assert!(languages.is_sorted_by_key(order), "{languages:?}");
    let rust = languages
        .iter()
        .find(|language| language["language"] == "rust")
        .ok_or("the configured Rust entry is reported")?;
    assert_eq!(
        rust,
        &json!({
            "language": "rust", "files": 1, "symbols": 1, "enabled": true, "syntax": true,
            "execution": false, "include": ["src/**/*.rs"], "exclude": ["src/generated/**"],
            "lsp": {"process": "rust", "state": "stopped"}
        })
    );
    assert!(compact.starts_with("workspace map\n"), "{compact}");
    assert!(
        compact.contains(concat!(
            "\trust: 1 file | 1 symbol\n",
            "\t\tinclude: src/**/*.rs\n",
            "\t\texclude: src/generated/**\n",
        )),
        "{compact}"
    );
    assert!(compact.contains("\t\tlsp: rust | stopped\n"), "{compact}");
    let unused_names = languages
        .iter()
        .filter(|language| !indexed(language))
        .filter_map(|language| language["language"].as_str())
        .collect::<Vec<_>>();
    assert!(!unused_names.is_empty());
    assert!(compact.contains(&format!(
        "\tunused, but can be configured: [{}]\n",
        unused_names.join(", ")
    )));
    assert!(!compact.contains("source"), "{compact}");
    assert!(body.get("source").is_none(), "{body}");
    assert_single_map_page(&body);

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cached_map_refuses_after_root_is_removed() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    std::fs::write(workspace.join("lib.rs"), "pub fn beacon() {}\n")?;
    std::fs::write(
        workspace.join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    let (client, server_task) = workspace_client::served_root(&workspace).await?;
    // Remove the served path atomically while the server may still write files.
    std::fs::rename(&workspace, directory.path().join("removed"))?;

    let refused = client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await
        .expect_err("a removed workspace root must refuse cached resource reads");
    let rmcp::ServiceError::McpError(error) = refused else {
        return Err(format!("expected an MCP error: {refused}").into());
    };
    assert_eq!(
        error.data.as_ref().and_then(|data| data.get("code")),
        Some(&json!("resource_not_found")),
        "{error:?}"
    );

    client.cancel().await?;
    server_task.await?;
    Ok(())
}
