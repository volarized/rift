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
const CONTEXT_DESCRIPTION: &str = "What to read, as `key=value` pairs joined by `&`. Required when the repository has more than one checkout: start with `worktree=` and the worktree name or the folder you work in. With one checkout, the default is its live files. Examples: `worktree=agent-a`, `revision=main`, `worktree=agent-a&revision=HEAD~1`, `package=pkg:cargo/serde@1.0.228`, `project=docs-site`. `revision` reads commits only; live files come from `worktree`. Each answer repeats the context it read.";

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
        fs::write(
            main.join("rift.toml"),
            "[dependencies]\nresolution = \"static\"\n\n[global]\nenabled = false\n",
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
        call_through(&self.client, tool, arguments).await
    }

    async fn names(&self, context: &str) -> TestResult<CallToolResult> {
        self.call("search", json!({"query": NAMES, "context": context}))
            .await
    }
}

async fn call_through(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tool: &'static str,
    arguments: Value,
) -> TestResult<CallToolResult> {
    let request = rmcp::model::CallToolRequestParams::new(tool)
        .with_arguments(arguments.as_object().cloned().ok_or("tool arguments")?);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let result = client.call_tool(request.clone()).await?;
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
            rift_history::fixture::printed_folder(root)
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

/// With two checkouts a branch reads the same commit whether or not a worktree is named, in
/// every tool and on both sides of a change; `HEAD` is each worktree's own, so a call that
/// names it alone is refused with the worktrees.
#[tokio::test]
async fn a_branch_needs_no_worktree_and_head_does() -> TestResult {
    let workspace = Workspace::serve().await?;
    let helper = "rift://symbol/rust/example_project#helper";
    for (tool, arguments) in [
        ("symbols", json!({"symbol": SELECTED})),
        ("edges", json!({"symbol": SELECTED, "direction": "out"})),
        ("flows", json!({"from": SELECTED, "to": helper})),
        ("search", json!({"query": NAMES})),
        (
            "sources",
            json!({"source": "rift://source?namespace=local&path=src/lib.rs"}),
        ),
    ] {
        let reading = |context: &str| {
            let mut arguments = arguments.clone();
            arguments["context"] = json!(context);
            arguments
        };
        let answer = workspace.call(tool, reading("revision=main")).await?;
        let named = workspace
            .call(tool, reading("worktree=.&revision=main"))
            .await?;
        assert_eq!(
            structured(&answer)?["context"],
            structured(&named)?["context"],
            "{tool}"
        );
        for context in ["revision=HEAD", "revision=HEAD~1", "revision=@"] {
            let refused = workspace
                .call(tool, reading(context))
                .await
                .err()
                .ok_or("a revision of one worktree names it")?
                .to_string();
            assert!(refused.contains("context is required"), "{tool}: {refused}");
            assert!(refused.contains("worktree=agent-a"), "{tool}: {refused}");
        }
    }
    let answer = workspace.names("revision=main").await?;
    assert_eq!(names(&answer)?, ["baseline_only", "helper", "selected"]);
    let answer = workspace.names("worktree=agent-a&revision=HEAD~1").await?;
    assert_eq!(names(&answer)?, ["baseline_only", "helper", "selected"]);

    for (from, to) in [
        ("revision=main", "revision=agent-a"),
        ("revision=agent-a", "revision=main"),
    ] {
        let changed = workspace
            .call("change", json!({"from": from, "to": to}))
            .await?;
        let changed = text(&changed);
        assert!(changed.contains("baseline_only"), "{changed}");
        assert!(changed.contains("branch_only"), "{changed}");
    }
    let refused = workspace
        .call(
            "change",
            json!({"from": "revision=main", "to": "revision=HEAD"}),
        )
        .await
        .err()
        .ok_or("a side that reads HEAD names its worktree")?
        .to_string();
    assert!(refused.contains("context is required"), "{refused}");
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

/// Adds a worktree of `main` at HEAD, and gives its folder and the name Git stores for it.
fn add_named_worktree(main: &std::path::Path, name: &str) -> TestResult<(PathBuf, String)> {
    let folder = main.join(".claude/worktrees").join(name);
    git(
        main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            folder.to_str().ok_or("worktree path")?,
            "HEAD",
        ],
    );
    let folder = folder.canonicalize()?;
    let name = rift_history::Repository::open(&folder)?
        .worktrees()?
        .into_iter()
        .find(|worktree| worktree.root() == folder)
        .and_then(|worktree| worktree.name().map(str::to_owned))
        .ok_or("stored worktree name")?;
    Ok((folder, name))
}

#[tokio::test]
async fn worktree_names_round_trip_through_every_tool_escapes() -> TestResult {
    round_trip(0, &["space name", "%", "%25", "&"]).await
}

#[tokio::test]
async fn worktree_names_round_trip_through_every_tool_separators() -> TestResult {
    round_trip(4, &["#", "?", "=", "+"]).await
}

#[tokio::test]
async fn worktree_names_round_trip_through_every_tool_unicode() -> TestResult {
    round_trip(8, &["ü", "u\u{308}", "日本"]).await
}

/// Printed addresses and contexts read back unchanged in every tool (#2004).
async fn round_trip(first: usize, names: &[&str]) -> TestResult {
    use rift_protocol::context::{ReadContext, Worktree};

    let workspace = Workspace::serve().await?;
    for (index, &name) in (first..).zip(names) {
        // Windows forbids question marks in folder names, so Git cannot create that checkout.
        if cfg!(windows) && name == "?" {
            continue;
        }
        let (folder, name) = add_named_worktree(&workspace.main, &format!("tree-{index}-{name}"))?;
        write_library(&folder, "tree_only")?;
        let context = ReadContext::default()
            .with_worktree(Worktree::Name(name.clone()))
            .value();
        let first = workspace
            .call("symbols", json!({"symbol": SELECTED, "context": context}))
            .await?;
        let copied = structured(&first)?["context"]["value"]
            .as_str()
            .ok_or("printed context")?;
        assert_eq!(copied, context);
        let source = live_addresses(&first, true)?
            .into_iter()
            .next()
            .ok_or("printed source")?;
        assert_eq!(source.selector("worktree"), Some(name.as_str()));
        let source = source.as_str();
        let helper = "rift://symbol/rust/example_project#helper";
        for (tool, arguments) in [
            ("sources", json!({"source": source, "context": copied})),
            (
                "symbols",
                json!({"symbol": SELECTED, "source": source, "context": copied}),
            ),
            (
                "edges",
                json!({"symbol": SELECTED, "source": source, "direction": "out", "context": copied}),
            ),
            (
                "flows",
                json!({"from": source, "to": helper, "context": copied}),
            ),
            (
                "search",
                json!({"query": format!("SELECT ?unit {{ ?element a :SyntaxElement; :of <{SELECTED}>; :range [ :unit ?unit ] }}"), "context": copied}),
            ),
            ("change", json!({"from": "worktree=.", "to": copied})),
        ] {
            let answer = workspace.call(tool, arguments).await?;
            if tool == "sources" {
                assert!(text(&answer).contains("helper();"), "{name}: {answer:?}");
            }
            for address in live_addresses(&answer, !matches!(tool, "edges" | "flows"))? {
                let selected = address.selector("worktree").ok_or("source worktree")?;
                let read_context = if selected == "." {
                    "worktree=."
                } else {
                    copied
                };
                assert!(selected == "." || selected == name, "{tool}: {address}");
                workspace
                    .call(
                        "sources",
                        json!({
                            "source": address.as_str(), "context": read_context,
                        }),
                    )
                    .await?;
            }
        }
    }
    workspace.stop().await
}

/// A client in a linked worktree compares the main one with it, and each address of the answer
/// reads back under the context of its own side.
#[tokio::test]
async fn a_change_from_a_linked_worktree_reads_the_main_one() -> TestResult {
    let workspace = Workspace::serve().await?;
    let lock = crate::election::read_serving(&workspace.main).ok_or("serving repository")?;
    let upstream =
        crate::proxy::connect_recorded_for_root(&lock, Duration::from_secs(30), &workspace.agent)
            .await?;
    let identity = crate::identity::product_identity(BuildCheckout::Unversioned).await?;
    let (client, connection) =
        crate::proxy::proxied_client(&workspace.agent, identity, upstream, vec![]).await?;

    let changed = call_through(
        &client,
        "change",
        json!({"from": "worktree=.", "to": "worktree=agent-a"}),
    )
    .await?;
    let rendered = text(&changed);
    assert!(rendered.contains("main_only"), "{rendered}");
    assert!(rendered.contains("agent_only"), "{rendered}");
    let mut sides = std::collections::BTreeSet::new();
    for address in live_addresses(&changed, true)? {
        let side = address
            .selector("worktree")
            .ok_or_else(|| format!("{address} names no worktree"))?;
        let read = json!({"source": address.as_str(), "context": format!("worktree={side}")});
        call_through(&client, "sources", read).await?;
        sides.insert(side.to_owned());
    }
    assert_eq!(sides.into_iter().collect::<Vec<_>>(), [".", "agent-a"]);

    client.cancel().await?;
    connection.await??;
    workspace.stop().await
}

/// The worktree whose live files a change compares answers it. The addresses of the commit
/// beside them name no other worktree, so all of them read back under the context in use.
#[tokio::test]
async fn a_change_of_a_worktree_reads_back_under_its_context() -> TestResult {
    let workspace = Workspace::serve().await?;
    for (from, declared) in [
        ("worktree=.&revision=HEAD", "baseline_only"),
        ("revision=main", "baseline_only"),
        ("worktree=agent-a&revision=HEAD", "branch_only"),
    ] {
        let changed = workspace
            .call("change", json!({"from": from, "to": "worktree=agent-a"}))
            .await?;
        let rendered = text(&changed);
        assert!(rendered.contains(declared), "{from}: {rendered}");
        assert!(rendered.contains("agent_only"), "{from}: {rendered}");
        assert!(!rendered.contains("main_only"), "{from}: {rendered}");
        for address in live_addresses(&changed, true)? {
            let read = json!({"source": address.as_str(), "context": "worktree=agent-a"});
            workspace.call("sources", read).await?;
        }
    }
    workspace.stop().await
}

/// The full id of the commit `name` names in the checkout at `root`.
fn commit_named(root: &std::path::Path, name: &str) -> TestResult<String> {
    let repository = rift_history::Repository::open(root)?;
    Ok(repository.resolve(name)?.commit_id())
}

/// The commits of the main checkout and of the linked one, where the first is tagged `v1`.
fn two_commits(workspace: &Workspace) -> TestResult<(String, String)> {
    git(&workspace.main, &["tag", "-a", "-m", "first", "v1", "main"]);
    let first = commit_named(&workspace.main, "HEAD")?;
    let second = commit_named(&workspace.agent, "HEAD")?;
    assert_ne!(first, second);
    Ok((first, second))
}

/// Asserts that a source at `name`, read in `worktree`, answers in every tool as the source at
/// the full `commit` does.
async fn assert_named_revision(
    workspace: &Workspace,
    worktree: &str,
    name: &str,
    commit: &str,
) -> TestResult {
    let context = format!("worktree={worktree}");
    let file = format!("rift://source?namespace=local&revision={commit}&path=src/lib.rs");
    let whole = json!({"symbol": SELECTED, "source": file, "context": context});
    let whole = workspace.call("symbols", whole).await?;
    let written = live_addresses(&whole, true)?
        .into_iter()
        .next()
        .ok_or("source at the commit")?;
    assert_eq!(written.selector("revision"), Some(commit));
    let named = written.with_selector("revision", name)?;
    let helper = "rift://symbol/rust/example_project#helper";
    for (tool, field, arguments) in [
        ("symbols", "symbols", json!({"symbol": SELECTED})),
        (
            "edges",
            "symbols",
            json!({"symbol": SELECTED, "direction": "out"}),
        ),
        ("sources", "sources", json!({})),
        ("flows", "flows", json!({"to": helper})),
    ] {
        let mut answers = Vec::new();
        for source in [&named, &written] {
            let mut arguments = arguments.clone();
            let argument = if tool == "flows" { "from" } else { "source" };
            arguments[argument] = json!(source.as_str());
            arguments["context"] = json!(context);
            let answer = workspace.call(tool, arguments).await?;
            answers.push(structured(&answer)?[field].clone());
        }
        assert!(answers[1].is_array(), "{tool}: {answers:?}");
        assert_eq!(answers[0], answers[1], "{tool} {worktree} {name}");
    }
    Ok(())
}

/// A source at `HEAD` or the branch of its checkout answers as at its full commit (#2098).
#[tokio::test]
async fn a_source_at_head_or_its_branch_answers_as_its_commit() -> TestResult {
    let workspace = Workspace::serve().await?;
    let (first, _) = two_commits(&workspace)?;
    assert_named_revision(&workspace, ".", "HEAD", &first).await?;
    assert_named_revision(&workspace, ".", "main", &first).await?;
    workspace.stop().await
}

/// A source at a tag or a short commit id answers as at its full commit (#2098).
#[tokio::test]
async fn a_source_at_a_tag_or_a_short_id_answers_as_its_commit() -> TestResult {
    let workspace = Workspace::serve().await?;
    let (first, _) = two_commits(&workspace)?;
    assert_named_revision(&workspace, ".", "v1", &first).await?;
    assert_named_revision(&workspace, ".", &first[..8], &first).await?;
    workspace.stop().await
}

/// A source at the branch of another worktree answers as at its full commit (#2098).
#[tokio::test]
async fn a_source_at_another_branch_answers_as_its_commit() -> TestResult {
    let workspace = Workspace::serve().await?;
    let (_, second) = two_commits(&workspace)?;
    assert_named_revision(&workspace, ".", "agent-a", &second).await?;
    workspace.stop().await
}

/// `HEAD` and its parent are the ones of the linked worktree that the call reads (#2098).
#[tokio::test]
async fn a_source_at_head_of_a_linked_worktree_answers_as_its_commit() -> TestResult {
    let workspace = Workspace::serve().await?;
    let (first, second) = two_commits(&workspace)?;
    assert_named_revision(&workspace, "agent-a", "HEAD", &second).await?;
    assert_named_revision(&workspace, "agent-a", "HEAD~1", &first).await?;
    workspace.stop().await
}

/// `HEAD` in a source of a registered project is the one of that project's repository, not of
/// the repository the connection was opened in (#2098).
#[tokio::test]
async fn a_source_of_another_repository_at_head_answers_as_its_commit() -> TestResult {
    let workspace = Workspace::serve().await?;
    let other = Workspace::serve().await?;
    let changing = ["commit", "-q", "-m", "change library", "src/lib.rs"];
    git(&other.main, &changing);
    let commit = commit_named(&other.main, "HEAD")?;
    assert_ne!(commit, commit_named(&workspace.main, "HEAD")?);
    fs::write(
        workspace.main.join("rift.toml"),
        format!(
            "[dependencies]\nresolution = 'static'\n[global]\nenabled = false\n[projects]\nweb = '{}'\n",
            other.main.display()
        ),
    )?;
    let mut connected = Vec::new();
    for root in [&workspace.main, &other.main] {
        let lock = crate::election::read_serving(root).ok_or("serving repository")?;
        let connecting =
            crate::proxy::connect_recorded_for_root(&lock, Duration::from_secs(30), root);
        connected.push(connecting.await?);
    }
    let web = connected.pop().ok_or("connection to the project")?;
    let upstream = connected.pop().ok_or("connection to the repository")?;
    let identity = crate::identity::product_identity(BuildCheckout::Unversioned).await?;
    let (client, connection) =
        crate::proxy::proxied_client(&workspace.main, identity, upstream, vec![("web", web)])
            .await?;
    for (tool, mut arguments) in [
        ("symbols", json!({"symbol": SELECTED})),
        ("edges", json!({"symbol": SELECTED, "direction": "out"})),
    ] {
        arguments["context"] = json!("project=web&worktree=.");
        let mut answers = Vec::new();
        for revision in [commit.as_str(), "HEAD"] {
            arguments["source"] = json!(format!(
                "rift://source?namespace=local&project=web&revision={revision}&path=src/lib.rs"
            ));
            let answer = call_through(&client, tool, arguments.clone()).await?;
            if tool == "symbols" {
                for address in live_addresses(&answer, true)? {
                    assert_eq!(address.selector("revision"), Some(commit.as_str()));
                }
            }
            answers.push(structured(&answer)?["symbols"].clone());
        }
        assert!(answers[0].is_array(), "{tool}: {answers:?}");
        assert_eq!(answers[0], answers[1], "{tool}");
    }
    client.cancel().await?;
    connection.await??;
    other.stop().await?;
    workspace.stop().await
}

/// A source in a submodule at `HEAD` or a branch reads the child commit which that commit of
/// the project records, as it does at the full commit (#2098).
#[tokio::test]
async fn a_source_in_a_submodule_at_a_named_revision_answers_as_its_commit() -> TestResult {
    let workspace = Workspace::serve().await?;
    let origin = tempfile::tempdir()?;
    init(origin.path());
    fs::create_dir_all(origin.path().join("src"))?;
    fs::write(
        origin.path().join("Cargo.toml"),
        "[package]\nname = 'child'\nversion = '0.1.0'\nedition = '2024'\n",
    )?;
    fs::write(origin.path().join("src/lib.rs"), "pub fn recorded() {}\n")?;
    commit_all(origin.path(), "add child");
    let folder = origin.path().to_str().ok_or("child path")?;
    let adding = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
    git(
        &workspace.main,
        &[&adding[..], &[folder, "modules/child"]].concat(),
    );
    // Staged alone: the linked worktree lies in this checkout and is no file of it.
    git(&workspace.main, &["commit", "-q", "-m", "add submodule"]);

    let commit = commit_named(&workspace.main, "HEAD")?;
    let mut answers = Vec::new();
    for revision in [commit.as_str(), "HEAD", "main", &commit[..8]] {
        let source = SourceAddress::builder(
            SourceNamespace::Local,
            rift_protocol::identity::SourceTarget::Path("src/lib.rs".to_owned()),
        )
        .selector("submodule", "modules/child")
        .selector("revision", revision)
        .build()?;
        let arguments = json!({
            "symbol": "rift://symbol/rust/child#recorded",
            "source": source.as_str(),
            "context": "worktree=.",
        });
        let answer = workspace.call("symbols", arguments).await?;
        for address in live_addresses(&answer, true)? {
            assert_eq!(address.selector("submodule"), Some("modules/child"));
            assert_eq!(address.selector("revision"), Some(commit.as_str()));
        }
        answers.push((revision, structured(&answer)?["symbols"].clone()));
    }
    for (revision, answer) in &answers {
        assert_eq!(answer, &answers[0].1, "{revision}");
    }
    workspace.stop().await
}

/// Every tool that takes a source address refuses one of another worktree than its context,
/// and reads it under the context of its own worktree, by name or by folder.
#[tokio::test]
async fn an_address_of_another_worktree_is_refused_in_every_tool() -> TestResult {
    let workspace = Workspace::serve().await?;
    let first = workspace
        .call(
            "symbols",
            json!({"symbol": SELECTED, "context": "worktree=agent-a"}),
        )
        .await?;
    let source = live_addresses(&first, true)?
        .into_iter()
        .next()
        .ok_or("source of the first answer")?;
    let source = source.as_str();
    let helper = "rift://symbol/rust/example_project#helper";
    for (tool, arguments) in [
        ("sources", json!({"source": [source]})),
        ("symbols", json!({"symbol": SELECTED, "source": source})),
        (
            "edges",
            json!({"symbol": SELECTED, "direction": "out", "source": source}),
        ),
        ("flows", json!({"from": source, "to": helper})),
    ] {
        let mut arguments = arguments;
        arguments["context"] = json!("worktree=.");
        let refused = workspace
            .call(tool, arguments)
            .await
            .err()
            .ok_or("an address of another worktree")?
            .to_string();
        assert!(
            refused.contains("names worktree agent-a, but context worktree=. reads it"),
            "{tool}: {refused}"
        );
    }
    let folder = format!("worktree={}", workspace.agent.join("src").display());
    for context in ["worktree=agent-a", folder.as_str()] {
        workspace
            .call("sources", json!({"source": [source], "context": context}))
            .await?;
    }
    let own = "rift://source?namespace=local&worktree=.&path=src/lib.rs";
    let list = workspace
        .call(
            "sources",
            json!({"source": [source, own], "context": "worktree=."}),
        )
        .await?;
    let entries = &structured(&list)?["sources"];
    assert!(
        entries[0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("names worktree agent-a")),
        "{entries}"
    );
    assert!(
        entries[1]["text"]
            .as_str()
            .is_some_and(|text| text.contains("main_only")),
        "{entries}"
    );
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

/// A connection started in a removed checkout still reads the main checkout and commits
/// through the same repository server (#2035).
#[tokio::test]
async fn a_removed_client_checkout_keeps_other_contexts_readable() -> TestResult {
    let workspace = Workspace::serve().await?;
    let lock = crate::election::read_serving(&workspace.main).ok_or("serving repository")?;
    let upstream =
        crate::proxy::connect_recorded_for_root(&lock, Duration::from_secs(30), &workspace.agent)
            .await?;
    let identity = crate::identity::product_identity(BuildCheckout::Unversioned).await?;
    let (client, connection) =
        crate::proxy::proxied_client(&workspace.agent, identity, upstream, vec![]).await?;
    git(
        &workspace.main,
        &[
            "worktree",
            "remove",
            "--force",
            workspace.agent.to_str().ok_or("worktree path")?,
        ],
    );
    for (context, expected) in [
        ("worktree=.", "main_only"),
        ("revision=main", "baseline_only"),
    ] {
        let request = json!({"query": NAMES, "context": context});
        let answer = call_through(&client, "search", request).await?;
        assert!(names(&answer)?.contains(&expected), "{answer:?}");
    }
    let resource = client
        .read_resource(rmcp::model::ReadResourceRequestParams::new(
            "rift://source?namespace=local&worktree=.&path=src/lib.rs",
        ))
        .await?;
    assert!(
        resource.contents.iter().any(|content| matches!(content,
            rmcp::model::ResourceContents::TextResourceContents { text, .. }
                if text.contains("main_only")
        )),
        "{resource:?}"
    );
    let request = rmcp::model::CallToolRequestParams::new("search")
        .with_arguments(serde_json::from_value(json!({"query": NAMES}))?);
    let refused = client.call_tool(request).await?;
    assert_eq!(refused.is_error, Some(true));
    assert!(text(&refused).contains("agent-a"), "{refused:?}");
    client.cancel().await?;
    connection.await??;
    workspace.stop().await
}

/// Missing saved projects do not prevent initialization or reads of the primary project
/// on the same connection (#2033).
#[tokio::test]
async fn a_proxy_starts_and_reads_beside_a_missing_registered_folder() -> TestResult {
    let workspace = Workspace::serve().await?;
    fs::write(
        workspace.main.join("rift.toml"),
        "[dependencies]\nresolution = 'static'\n[global]\nenabled = false\n[projects]\nweb = '../web'\n",
    )?;
    let lock = crate::election::read_serving(&workspace.main).ok_or("serving repository")?;
    let upstream =
        crate::proxy::connect_recorded_for_root(&lock, Duration::from_secs(30), &workspace.main)
            .await?;
    let identity = crate::identity::product_identity(BuildCheckout::Unversioned).await?;
    let (client, connection) =
        crate::proxy::proxied_client(&workspace.main, identity, upstream, vec![]).await?;
    let answer = call_through(
        &client,
        "search",
        json!({"query": NAMES, "context": "worktree=."}),
    )
    .await?;
    assert!(names(&answer)?.contains(&"main_only"), "{answer:?}");
    let request = rmcp::model::CallToolRequestParams::new("search").with_arguments(
        serde_json::from_value(json!({"query": NAMES, "context": "project=web"}))?,
    );
    let refused = client.call_tool(request).await?;
    assert_eq!(refused.is_error, Some(true));
    let text = text(&refused);
    for detail in ["web", "../web", "rift.toml", "restore the folder"] {
        assert!(text.contains(detail), "{text}");
    }
    client.cancel().await?;
    connection.await??;
    workspace.stop().await
}
