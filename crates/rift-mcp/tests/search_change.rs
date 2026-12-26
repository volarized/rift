//! Drives `search`'s `change` block through a live rmcp client over a committed fixture
//! workspace: an introduced declaration, a removed one, a signature change, a comparison
//! against the working tree's uncommitted edits, and the refusals a comparison answers.

use crate::hermetic_search;
use crate::workspace_client;

use std::fs;

use rift_history::fixture::{commit_all, git, init};
use rift_index::WorkspaceIndexLimits;
use rift_mcp::RiftMcp;
use rift_protocol::error::ErrorCode;
use rmcp::ServiceExt as _;
use serde_json::{Value, json};
use workspace_client::{
    TestResult, call_retrying_acceptance, captured_owner, failed_call, served_root, tool_request,
};

/// The baseline revision, tagged `baseline`: one declaration that stays, one that a later
/// revision removes, and one whose signature a later revision widens.
const BASELINE: &[(&str, &str)] = &[
    ("src/kept.rs", "pub fn kept() {}\n"),
    ("src/gone.rs", "pub fn gone() {}\n"),
    ("src/shifted.rs", "pub fn shifted() {}\n"),
];

/// The head revision: `src/gone.rs` is deleted, `shifted` takes a parameter, and
/// `src/added.rs` arrives.
const HEAD: &[(&str, &str)] = &[
    ("src/shifted.rs", "pub fn shifted(flag: bool) {}\n"),
    ("src/added.rs", "pub fn added() {}\n"),
];

/// One served workspace holding both revisions, with `baseline` tagged on the first.
async fn served_change_workspace() -> TestResult<(
    tempfile::TempDir,
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
)> {
    let directory = tempfile::tempdir()?;
    fs::write(
        directory.path().join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    write_all(
        directory.path(),
        &[
            (
                "Cargo.toml",
                "[package]\nname='fixture'\nversion='0.0.0'\nedition='2024'\n[lib]\npath='src/lib.rs'\n",
            ),
            (
                "src/lib.rs",
                "pub mod kept;\npub mod gone;\npub mod shifted;\npub mod added;\n",
            ),
        ],
    )?;
    write_all(directory.path(), BASELINE)?;
    init(directory.path());
    commit_baseline(directory.path())?;
    fs::remove_file(directory.path().join("src/gone.rs"))?;
    write_all(directory.path(), HEAD)?;
    commit_all(directory.path(), "head");
    let (client, server_task) = served_root(directory.path()).await?;
    Ok((directory, client, server_task))
}

fn write_all(root: &std::path::Path, files: &[(&str, &str)]) -> TestResult {
    for (name, source) in files {
        let path = root.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, source)?;
    }
    Ok(())
}

fn commit_baseline(root: &std::path::Path) -> TestResult {
    crate::global_api::configure_empty(root)?;
    fs::File::options()
        .write(true)
        .open(root.join("rift.toml"))?
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))?;
    commit_all(root, "baseline");
    git(root, &["tag", "baseline"]);
    Ok(())
}

fn results(structured: &Value) -> &[Value] {
    structured["results"].as_array().map_or(&[], Vec::as_slice)
}

#[tokio::test]
async fn search_context_branch_and_service_override_read_committed_symbols() -> TestResult {
    let (directory, client, _server_task) = served_change_workspace().await?;
    git(directory.path(), &["branch", "codex-1", "baseline"]);
    let agent = directory.path().join("agent-a");
    git(
        directory.path(),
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
    fs::write(
        directory.path().join("src/added.rs"),
        "pub fn live_only() {}\n",
    )?;
    for (query, context, expected) in [
        (
            "SELECT ?name { ?symbol a :Symbol; :kind 'function'; :name ?name } ORDER BY ?name",
            "revision=main",
            "added",
        ),
        (
            "SELECT ?name { SERVICE :search { ?hit :query 'added'; :target 'symbol'; :symbol ?symbol . ?symbol :kind 'function'; :name ?name } }",
            "revision=main",
            "added",
        ),
        (
            "SELECT ?name { SERVICE :search { ?hit :query 'gone'; :target 'symbol'; :context 'revision=codex-1'; :symbol ?symbol . ?symbol :kind 'function'; :name ?name } }",
            "revision=main",
            "gone",
        ),
        (
            "SELECT ?name { SERVICE :search { ?hit :query 'gone'; :target 'symbol'; :context 'worktree=agent-a&revision=HEAD~1'; :symbol ?symbol . ?symbol :kind 'function'; :name ?name } }",
            "revision=main",
            "gone",
        ),
    ] {
        let structured = call_retrying_acceptance(
            &client,
            tool_request(
                "search",
                &json!({"query":query,"context":context,"max_results":100}),
            ),
        )
        .await?;
        let rows = structured["answer"]["bindings"]
            .as_array()
            .ok_or_else(|| format!("query answers rows: {structured}"))?;
        assert!(
            rows.iter().any(|row| row["name"]["value"] == expected),
            "{structured}"
        );
        assert_eq!(
            structured["context"]["value"], "worktree=.&revision=main",
            "{structured}"
        );
        assert_eq!(
            structured["context"]["ref"], "refs/heads/main",
            "{structured}"
        );
        assert!(
            structured["context"]["commit"].as_str().is_some(),
            "{structured}"
        );
    }
    client.cancel().await?;
    Ok(())
}

/// Each hit's declaration name, its change kind, and the paths it names on both sides.
fn changes(structured: &Value) -> Vec<(String, String, Value, Value)> {
    results(structured)
        .iter()
        .map(|hit| {
            (
                hit["hit"]["symbol"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                hit["change"]["kind"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                contribution_path(&hit["change"]["before"]),
                contribution_path(&hit["change"]["after"]),
            )
        })
        .collect()
}

#[tokio::test]
async fn search_change_answers_every_declaration_the_two_revisions_differ_in() -> TestResult {
    let (_directory, client, _server_task) = served_change_workspace().await?;

    let structured = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}},
                "include": {"source": true}
            }),
        ),
    )
    .await?;

    assert_eq!(
        changes(&structured),
        [
            (
                "added".to_owned(),
                "added".to_owned(),
                Value::Null,
                json!("src/added.rs")
            ),
            (
                "gone".to_owned(),
                "removed".to_owned(),
                json!("src/gone.rs"),
                Value::Null
            ),
            (
                "shifted".to_owned(),
                "modified".to_owned(),
                json!("src/shifted.rs"),
                json!("src/shifted.rs")
            ),
        ],
        "{structured}"
    );
    for hit in results(&structured) {
        assert_eq!(hit["matched_by"], json!(["change"]), "{hit}");
        assert!(hit["score"].is_null(), "a comparison ranks nothing: {hit}");
    }
    let removed = &results(&structured)[1];
    assert_eq!(
        removed["source"],
        json!("pub fn gone() {}"),
        "a removed declaration keeps its base-side source: {removed}"
    );
    assert_eq!(removed["path"], json!("src/gone.rs"), "{removed}");

    client.cancel().await?;
    Ok(())
}

/// The working tree as `head` answers the uncommitted edits against `baseline`: the same
/// three declarations the committed head revision answers, with nothing committed.
#[tokio::test]
async fn search_change_against_the_working_tree_answers_uncommitted_edits() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(
        directory.path().join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    write_all(directory.path(), BASELINE)?;
    init(directory.path());
    commit_baseline(directory.path())?;
    fs::remove_file(directory.path().join("src/gone.rs"))?;
    write_all(directory.path(), HEAD)?;
    let (client, _server_task) = served_root(directory.path()).await?;

    let structured = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({"change": {"from": {"revision": "baseline"}, "to": {}}}),
        ),
    )
    .await?;

    assert_eq!(
        changes(&structured),
        [
            (
                "added".to_owned(),
                "added".to_owned(),
                Value::Null,
                json!("src/added.rs")
            ),
            (
                "gone".to_owned(),
                "removed".to_owned(),
                json!("src/gone.rs"),
                Value::Null
            ),
            (
                "shifted".to_owned(),
                "modified".to_owned(),
                json!("src/shifted.rs"),
                json!("src/shifted.rs")
            ),
        ],
        "{structured}"
    );
    assert!(
        structured["warnings"].as_array().is_none_or(Vec::is_empty),
        "{structured}"
    );

    client.cancel().await?;
    Ok(())
}

/// `head` defaults to `HEAD`, so a comparison naming `base` alone answers the same set.
#[tokio::test]
async fn search_change_with_base_alone_compares_against_head() -> TestResult {
    let (_directory, client, _server_task) = served_change_workspace().await?;

    let structured = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}}),
        ),
    )
    .await?;

    let names: Vec<String> = changes(&structured).into_iter().map(|hit| hit.0).collect();
    assert_eq!(names, ["added", "gone", "shifted"], "{structured}");

    client.cancel().await?;
    Ok(())
}

/// A comparison reaches declarations alone, so a `file` target carries no change hit.
#[tokio::test]
async fn search_change_with_a_file_target_answers_an_empty_page() -> TestResult {
    let (_directory, client, _server_task) = served_change_workspace().await?;

    let structured = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}, "target": "file"}),
        ),
    )
    .await?;

    assert!(results(&structured).is_empty(), "{structured}");

    client.cancel().await?;
    Ok(())
}

/// The refusals a comparison answers, each with the wire code the served surface carries.
#[tokio::test]
async fn search_change_refuses_the_requests_it_cannot_answer() -> TestResult {
    let (_directory, client, _server_task) = served_change_workspace().await?;

    let seed = captured_owner(&client, "kept", "src/kept.rs").await?;

    let refusals = [
        (
            json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}, "revision": "main"}),
            ErrorCode::InvalidRequest,
        ),
        (
            json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}, "query": "kept"}),
            ErrorCode::InvalidRequest,
        ),
        (
            json!({
                "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}},
                "traversal": {"seed": seed}
            }),
            ErrorCode::CapabilityUnavailable,
        ),
        (
            json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}, "scope": "all"}),
            ErrorCode::InvalidRequest,
        ),
        (
            json!({"change": {"from": {"revision": "no-such-branch"}, "to": {"revision": "HEAD"}}}),
            ErrorCode::ResourceNotFound,
        ),
    ];

    for (arguments, code) in refusals {
        let failure = failed_call(
            client
                .call_tool(tool_request("search_retrieval", &arguments))
                .await,
        )?;
        assert_eq!(
            failure.code, code,
            "arguments={arguments}, failure={failure:?}"
        );
    }

    client.cancel().await?;
    Ok(())
}

/// A workspace whose `[providers.history]` table is off serves no committed source, so a
/// comparison refuses the way every other revision read does.
#[tokio::test]
async fn search_change_refuses_a_workspace_with_history_disabled() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(
        directory.path().join("rift.toml"),
        format!(
            "{}\n[providers.history]\nenabled = false\n",
            hermetic_search::HERMETIC_TABLES
        ),
    )?;
    write_all(directory.path(), BASELINE)?;
    init(directory.path());
    commit_baseline(directory.path())?;
    let (client, _server_task) = served_root(directory.path()).await?;

    let failure = failed_call(
        client
            .call_tool(tool_request(
                "search_retrieval",
                &json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}}),
            ))
            .await,
    )?;
    assert_eq!(
        failure.code,
        ErrorCode::CapabilityUnavailable,
        "{failure:?}"
    );

    client.cancel().await?;
    Ok(())
}

/// The `change` tool reads the same comparison as a search with a `change` block, so it
/// refuses with the same error, whichever states its two sides name.
#[tokio::test]
async fn change_refuses_a_workspace_with_history_disabled() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(
        directory.path().join("rift.toml"),
        format!(
            "{}\n[providers.history]\nenabled = false\n",
            hermetic_search::HERMETIC_TABLES
        ),
    )?;
    write_all(directory.path(), BASELINE)?;
    init(directory.path());
    commit_baseline(directory.path())?;
    let (client, _server_task) = served_root(directory.path()).await?;

    let search = json!({"change": {"from": {"revision": "baseline"}, "to": {}}});
    let searched = failed_call(
        client
            .call_tool(tool_request("search_retrieval", &search))
            .await,
    )?;
    assert!(
        searched.message.contains("providers.history disabled"),
        "the refusal names the setting: {searched:?}"
    );
    for arguments in [
        json!({"from": "revision=baseline"}),
        json!({"to": "revision=HEAD"}),
        json!({"from": "revision=baseline", "to": "revision=HEAD"}),
        json!({}),
    ] {
        let failure = failed_call(client.call_tool(tool_request("change", &arguments)).await)?;
        assert_eq!(
            failure.code,
            ErrorCode::CapabilityUnavailable,
            "arguments={arguments}, failure={failure:?}"
        );
        assert_eq!(failure.message, searched.message, "arguments={arguments}");
    }

    client.cancel().await?;
    Ok(())
}

/// A workspace no repository versions has no committed revision to compare, so a
/// comparison refuses the way a revision read does.
#[tokio::test]
async fn search_change_refuses_a_workspace_with_no_repository() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(
        directory.path().join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    write_all(directory.path(), BASELINE)?;
    crate::global_api::configure_empty(directory.path())?;
    let server = RiftMcp::build(directory.path(), WorkspaceIndexLimits::default()).await?;
    let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let service = server
            .serve(server_transport)
            .await
            .expect("server must initialize");
        service.waiting().await.expect("server must stop cleanly");
    });
    let client = ().serve(client_transport).await?;

    let failure = failed_call(
        client
            .call_tool(tool_request(
                "search_retrieval",
                &json!({"change": {"from": {"revision": "main"}, "to": {"revision": "HEAD"}}}),
            ))
            .await,
    )?;
    assert_eq!(
        failure.code,
        ErrorCode::CapabilityUnavailable,
        "{failure:?}"
    );

    client.cancel().await?;
    server_task.abort();
    Ok(())
}

/// A declaration that moved between two paths comes back as one `moved` hit carrying both
/// sides' paths, and its identity reads the head side.
#[tokio::test]
async fn search_change_pairs_a_declaration_moved_between_paths() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(
        directory.path().join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    write_all(
        directory.path(),
        &[
            (
                "Cargo.toml",
                "[package]\nname='move_fixture'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='src/lib.rs'\n",
            ),
            ("src/lib.rs", "pub mod from;\npub mod to;\n"),
            ("src/from.rs", "pub fn travelled() {}\n"),
        ],
    )?;
    init(directory.path());
    commit_baseline(directory.path())?;
    fs::remove_file(directory.path().join("src/from.rs"))?;
    write_all(
        directory.path(),
        &[("src/to.rs", "pub fn travelled() {}\n")],
    )?;
    commit_all(directory.path(), "head");
    let (client, _server_task) = served_root(directory.path()).await?;

    let structured = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}}),
        ),
    )
    .await?;

    assert_eq!(
        changes(&structured),
        [(
            "travelled".to_owned(),
            "modified".to_owned(),
            json!("src/from.rs"),
            json!("src/to.rs")
        )],
        "{structured}"
    );
    assert_eq!(
        results(&structured)[0]["hit"]["symbol"]["fqdn"],
        json!(captured_owner(&client, "travelled", "src/to.rs").await?),
        "{structured}"
    );

    client.cancel().await?;
    Ok(())
}

fn contribution_path(identity: &Value) -> Value {
    let source = identity["source"]
        .as_str()
        .and_then(|value| rift_protocol::identity::SourceAddress::parse(value).ok());
    match source
        .as_ref()
        .map(rift_protocol::identity::SourceAddress::target)
    {
        Some(rift_protocol::identity::SourceTarget::Path(path)) => Value::String(path.clone()),
        _ => Value::Null,
    }
}
