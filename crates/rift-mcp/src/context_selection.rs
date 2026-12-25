//! Context selection through one live MCP connection to a repository server.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use crate::{BuildCheckout, ElectedServer, TokenCheck, serve_repository_elected};
use rift_history::fixture::{commit_all, git, init};
use rift_protocol::identity::{SOURCE_ADDRESS_PREFIX, SourceAddress, SourceNamespace};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const NAMES: &str =
    "SELECT ?name { ?symbol a :Symbol; :kind 'function'; :name ?name } ORDER BY ?name";
const SELECTED: &str = "rift://symbol/rust/example_project#selected";
const CONTEXT_DESCRIPTION: &str = "What to read, as `key=value` pairs joined by `&`. Required when the repository has more than one checkout: start with `worktree=` and the worktree name or the folder you work in. With one checkout, the default is its live files. Examples: `worktree=agent-a`, `revision=main`, `worktree=agent-a&revision=HEAD~1`, `package=pkg:cargo/serde@1.0.228`, `project=docs-site&profile=docs`. `revision` reads commits only; live files come from `worktree`. `project` names a project from the `[projects]` table of `rift.toml`; `worktree`, `revision` and `profile` are then read in that project. Each answer repeats the context it read.";

struct Workspace {
    _directory: tempfile::TempDir,
    main: PathBuf,
    agent: PathBuf,
    client: rmcp::service::RunningService<rmcp::RoleClient, ()>,
    server: ElectedServer,
    connection: tokio::task::JoinHandle<Result<(), rift_error::RiftError>>,
    shutdown: CancellationToken,
}

impl Workspace {
    async fn serve() -> TestResult<Self> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().join("example-project");
        fs::create_dir_all(main.join("src"))?;
        fs::write(
            main.join("Cargo.toml"),
            "[package]\nname='example_project'\nversion='0.1.0'\nedition='2024'\n",
        )?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        drop(listener);
        fs::write(
            main.join("rift.toml"),
            format!(
                "[dependencies]\nresolution = \"static\"\n\n[server]\nport = {port}\n[global]\nenabled = false\n"
            ),
        )?;
        fs::File::options()
            .write(true)
            .open(main.join("rift.toml"))?
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))?;
        write_library(&main, "baseline_only")?;
        init(&main);
        commit_all(&main, "add library");
        let agent = main.join(".claude/worktrees/agent-a");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "agent-a",
                agent.to_str().ok_or("worktree path")?,
                "HEAD",
            ],
        );
        write_library(&agent, "branch_only")?;
        commit_all(&agent, "change library");
        write_library(&main, "main_only")?;
        write_library(&agent, "agent_only")?;
        let main = main.canonicalize()?;
        let agent = agent.canonicalize()?;
        let serving = crate::repository::repository_serving(&main).ok_or("repository")?;
        let shutdown = CancellationToken::new();
        let server = serve_repository_elected(
            serving,
            shutdown.clone(),
            rift_index::WorkspaceIndexLimits::default(),
            TokenCheck::Skipped,
            BuildCheckout::Unversioned,
        )
        .await?;
        // The production transport sends the worktree route on each request.
        let lock = crate::election::read_serving(&main).ok_or("serving repository")?;
        let upstream =
            crate::proxy::connect_recorded_for_root(&lock, Duration::from_secs(30), &main).await?;
        let identity = crate::identity::product_identity(BuildCheckout::Unversioned).await?;
        let (client, connection) =
            crate::proxy::proxied_client(&main, identity, upstream, vec![]).await?;
        Ok(Self {
            _directory: directory,
            main,
            agent,
            client,
            server,
            connection,
            shutdown,
        })
    }

    async fn stop(self) -> TestResult {
        self.client.cancel().await?;
        self.connection.await??;
        self.shutdown.cancel();
        let (guard, _, stopped) = self.server.stopped(Duration::from_secs(10)).await;
        stopped?;
        drop(guard);
        Ok(())
    }

    async fn call(&self, tool: &'static str, arguments: Value) -> TestResult<CallToolResult> {
        let request = rmcp::model::CallToolRequestParams::new(tool)
            .with_arguments(arguments.as_object().cloned().ok_or("tool arguments")?);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let result = self.client.call_tool(request.clone()).await?;
            if result.is_error != Some(true) {
                return Ok(result);
            }
            let retry = result
                .meta
                .as_ref()
                .and_then(|meta| meta.0.get("rift/error"))
                .and_then(|error| error["retry"].as_str());
            if retry != Some("same_request") || tokio::time::Instant::now() >= deadline {
                return Err(text(&result).into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn names(&self, context: &str) -> TestResult<CallToolResult> {
        self.call("search", json!({"query": NAMES, "context": context}))
            .await
    }
}

fn write_library(root: &std::path::Path, name: &str) -> TestResult {
    fs::write(
        root.join("src/lib.rs"),
        format!("pub fn {name}() {{}}\npub fn selected() {{ helper(); }}\npub fn helper() {{}}\n"),
    )?;
    Ok(())
}

fn structured(answer: &CallToolResult) -> TestResult<&Value> {
    answer
        .structured_content
        .as_ref()
        .ok_or_else(|| format!("structured answer: {answer:?}").into())
}

fn text(answer: &CallToolResult) -> String {
    answer
        .content
        .iter()
        .filter_map(|block| block.as_text())
        .map(|block| block.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn names(answer: &CallToolResult) -> TestResult<Vec<&str>> {
    Ok(structured(answer)?["answer"]["bindings"]
        .as_array()
        .ok_or("query rows")?
        .iter()
        .filter_map(|row| row["name"]["value"].as_str())
        .collect())
}

#[tokio::test]
async fn two_calls_on_one_connection_read_two_worktrees_at_once() -> TestResult {
    let workspace = Workspace::serve().await?;
    let (main, agent) = tokio::try_join!(
        workspace.names("worktree=."),
        workspace.names("worktree=agent-a"),
    )?;
    assert_eq!(names(&main)?, ["helper", "main_only", "selected"]);
    assert_eq!(names(&agent)?, ["agent_only", "helper", "selected"]);
    for (answer, value, root) in [
        (&main, "worktree=.", &workspace.main),
        (&agent, "worktree=agent-a", &workspace.agent),
    ] {
        assert_eq!(structured(answer)?["context"]["value"], value);
        assert_eq!(
            structured(answer)?["context"]["worktree"],
            root.display().to_string()
        );
    }
    workspace.stop().await
}

#[tokio::test]
async fn copied_context_lines_read_the_same_worktree_or_branch() -> TestResult {
    let workspace = Workspace::serve().await?;
    let folder = format!("worktree={}", workspace.agent.join("src").display());
    for (context, expected) in [
        ("worktree=.", "main_only"),
        (folder.as_str(), "agent_only"),
        ("worktree=.&revision=main", "baseline_only"),
        ("worktree=agent-a&revision=agent-a", "branch_only"),
        ("worktree=agent-a&revision=HEAD~1", "baseline_only"),
    ] {
        let answer = workspace.names(context).await?;
        assert!(names(&answer)?.contains(&expected), "{answer:?}");
        let rendered = text(&answer);
        let copied = rendered
            .lines()
            .find_map(|line| line.trim().strip_prefix("context: "))
            .ok_or_else(|| format!("context line: {rendered}"))?;
        let replayed = workspace.names(copied).await?;
        assert_eq!(names(&replayed)?, names(&answer)?, "{copied}");
        assert_eq!(
            structured(&replayed)?["context"],
            structured(&answer)?["context"],
            "{copied}"
        );
    }
    workspace.stop().await
}

fn source_addresses(value: &Value, found: &mut Vec<SourceAddress>) -> TestResult {
    match value {
        Value::String(value) if value.starts_with(SOURCE_ADDRESS_PREFIX) => {
            found.push(SourceAddress::parse(value)?);
        }
        Value::Array(values) => {
            for value in values {
                source_addresses(value, found)?;
            }
        }
        Value::Object(fields) => {
            for value in fields.values() {
                source_addresses(value, found)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The source addresses of `answer`, structured and printed. `printed_required` is false for
/// an answer whose text names places by path and line.
fn live_addresses(
    answer: &CallToolResult,
    printed_required: bool,
) -> TestResult<Vec<SourceAddress>> {
    let mut addresses = Vec::new();
    source_addresses(structured(answer)?, &mut addresses)?;
    assert!(!addresses.is_empty(), "{answer:?}");
    let rendered = text(answer);
    let mut printed = 0;
    for (start, _) in rendered.match_indices(SOURCE_ADDRESS_PREFIX) {
        let token = rendered[start..]
            .split(|character: char| {
                character.is_whitespace() || ['<', '>', '"'].contains(&character)
            })
            .next()
            .ok_or("printed source address")?;
        addresses.push(SourceAddress::parse(token)?);
        printed += 1;
    }
    assert!(!printed_required || printed > 0, "{rendered}");
    Ok(addresses)
}

#[tokio::test]
async fn live_addresses_name_their_worktree_in_every_read_answer() -> TestResult {
    let workspace = Workspace::serve().await?;
    for worktree in [".", "agent-a"] {
        let context = format!("worktree={worktree}");
        for (tool, mut arguments) in [
            ("symbols", json!({"symbol": SELECTED})),
            ("edges", json!({"symbol": SELECTED, "direction": "out"})),
            (
                "search",
                json!({"query": format!("SELECT ?unit {{ ?element a :SyntaxElement; :of <{SELECTED}>; :range [ :unit ?unit ] }}")}),
            ),
        ] {
            arguments["context"] = json!(context);
            let answer = workspace.call(tool, arguments).await?;
            let addresses = live_addresses(&answer, tool != "edges")?;
            for address in addresses {
                assert_eq!(address.namespace(), SourceNamespace::Local, "{address}");
                assert_eq!(address.selector("worktree"), Some(worktree), "{address}");
            }
        }
    }
    let changed = workspace
        .call(
            "change",
            json!({"from": "worktree=.", "to": "worktree=agent-a"}),
        )
        .await?;
    let addresses = live_addresses(&changed, true)?;
    for address in &addresses {
        assert_eq!(address.namespace(), SourceNamespace::Local, "{address}");
        assert!(
            matches!(address.selector("worktree"), Some("." | "agent-a")),
            "{address}"
        );
    }
    for name in [".", "agent-a"] {
        assert!(
            addresses
                .iter()
                .any(|address| address.selector("worktree") == Some(name))
        );
    }
    workspace.stop().await
}

#[tokio::test]
async fn a_source_from_an_answer_reads_back_in_the_worktree_it_names() -> TestResult {
    let workspace = Workspace::serve().await?;
    for worktree in [".", "agent-a"] {
        let context = format!("worktree={worktree}");
        let first = workspace
            .call("symbols", json!({"symbol": SELECTED, "context": context}))
            .await?;
        let source = live_addresses(&first, true)?
            .into_iter()
            .next()
            .ok_or("source of the first answer")?;
        assert_eq!(source.selector("worktree"), Some(worktree), "{source}");
        let again = workspace
            .call(
                "symbols",
                json!({"symbol": SELECTED, "context": context, "source": source.to_string()}),
            )
            .await?;
        for address in live_addresses(&again, true)? {
            assert_eq!(address.selector("worktree"), Some(worktree), "{address}");
        }
        let other = if worktree == "." { "agent-a" } else { "." };
        let refused = workspace
            .call(
                "symbols",
                json!({"symbol": SELECTED, "context": format!("worktree={other}"), "source": source.to_string()}),
            )
            .await;
        let failure = refused
            .err()
            .ok_or("a source of another worktree")?
            .to_string();
        assert!(
            failure.contains(&format!("worktree={other}")),
            "the failure names the worktree the call used: {failure}"
        );
    }
    workspace.stop().await
}

#[test]
fn every_tool_context_description_matches_tools_list_mock() {
    let tools = crate::schema::tool_listing();
    let mut described = Vec::new();
    for tool in &tools {
        let Some(context) = tool.input_schema["properties"].get("context") else {
            continue;
        };
        assert_eq!(context["description"], CONTEXT_DESCRIPTION, "{}", tool.name);
        described.push(tool.name.as_ref());
    }
    for name in ["symbols", "edges", "flows", "search"] {
        assert!(described.contains(&name), "{described:?}");
    }
}
