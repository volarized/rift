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
        format!(
            "{}\n[providers.syntax]\nmax_file = '16b'\nmax_syntax_elements = 8\nmax_depth = 2\n",
            hermetic_search::HERMETIC_TABLES
        ),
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
            json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}, "target": "file"}),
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

#[tokio::test]
async fn stored_answers_use_the_index_beside_git_for_a_fresh_comparison() -> TestResult {
    let (directory, client, task) = served_change_workspace().await?;
    let root = directory.path();
    let change = json!({"from":"revision=baseline","to":"revision=HEAD"});
    let expected = call_retrying_acceptance(&client, tool_request("change", &change)).await?;
    assert_eq!(expected["total"], 3);
    client.cancel().await?;
    task.await?;

    // Keep the exact key for this pair but give the checkout a different answer.
    let shared = root.join(".git/.rift/cache");
    let checkout = root.join(".rift/cache");
    fs::create_dir_all(root.join(".rift"))?;
    if shared.try_exists()? {
        fs::rename(&shared, &checkout)?;
    }
    let db = rusqlite::Connection::open(&checkout)?;
    assert_eq!(db.execute("UPDATE answers SET total=0", [])?, 1);
    drop(db);
    let (client, task) = served_root(root).await?;
    let actual = call_retrying_acceptance(&client, tool_request("change", &change)).await?;
    client.cancel().await?;
    task.await?;
    assert_eq!(actual, expected);
    assert!(shared.is_file());
    Ok(())
}

#[tokio::test]
async fn stored_answers_share_change_pages_across_restarts() -> TestResult {
    let (directory, client, task) = served_change_workspace().await?;
    let root = directory.path();
    let cache = root.join(".git/.rift/cache");
    let rows = || -> rusqlite::Result<(i64, i64)> {
        rusqlite::Connection::open_with_flags(&cache, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?
            .query_row("SELECT count(*), max(id) FROM answers", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
    };
    let change = json!({"from":"revision=baseline","to":"revision=HEAD","max_results":1});
    let first = call_retrying_acceptance(&client, tool_request("change", &change)).await?;
    assert_eq!(
        first["changes"].as_array().map(Vec::len),
        Some(1),
        "{first}"
    );
    assert_eq!(rows()?, (1, 1));
    client.cancel().await?;
    task.await?;

    let (client, task) = served_root(root).await?;
    let next = json!({"from":"revision=HEAD~1","to":"revision=HEAD","page":2,"max_results":1});
    let found = call_retrying_acceptance(&client, tool_request("change", &next)).await?;
    assert_eq!(found["total"], 3);
    assert_eq!(found["changes"][0]["kind"], "removed");
    assert_eq!(rows()?, (1, 1), "the second page reused the comparison");
    let reverse = json!({"from":"revision=HEAD","to":"revision=baseline"});
    call_retrying_acceptance(&client, tool_request("change", &reverse)).await?;
    assert_eq!(rows()?, (2, 2));
    fs::write(&cache, "damaged")?;
    call_retrying_acceptance(&client, tool_request("change", &change)).await?;
    assert_eq!(rows()?, (1, 1));
    client.cancel().await?;
    task.await?;

    let configuration = root.join("rift.toml");
    let mut settings = fs::read_to_string(&configuration)?;
    settings.push_str("\n[server.stored_answers]\nenabled = false\nsize = '1mb'\n");
    fs::write(configuration, settings)?;
    fs::write(&cache, "untouched")?;
    let (client, task) = served_root(root).await?;
    call_retrying_acceptance(&client, tool_request("change", &change)).await?;
    client.cancel().await?;
    task.await?;
    assert_eq!(fs::read_to_string(cache)?, "untouched");
    Ok(())
}

fn comparison_workspace([before, after]: [&str; 2]) -> TestResult<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    let origin = tempfile::tempdir()?;
    init(origin.path());
    fs::write(origin.path().join("child.py"), "def first(): pass\n")?;
    commit_all(origin.path(), "first");
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            origin.path().to_str().ok_or("origin")?,
            "vendor/child",
        ],
    );
    write_all(
        root,
        &[
            ("rift.toml", hermetic_search::HERMETIC_TABLES),
            (
                "Cargo.toml",
                "[package]\nname = 'kit'\nversion = '0.1.0'\n[dependencies]\nserde =\n",
            ),
            ("src/lib.rs", "// old\npub fn same() {}\n"),
            ("image.bin", before),
            ("old.txt", "moved\n"),
            ("outside/note.txt", "before\n"),
            ("ignored.txt", "before\n"),
            ("closed.txt", "before\n"),
        ],
    )?;
    commit_baseline(root)?;
    let child = root.join("vendor/child");
    fs::write(child.join("child.py"), "def second(): pass\n")?;
    commit_all(&child, "second");
    fs::rename(root.join("old.txt"), root.join("new.txt"))?;
    write_all(
        root,
        &[
            ("Cargo.toml", "[package]\nname = 'kit'\nversion = '0.1.0'\n"),
            ("src/lib.rs", "// new\npub fn same() {}\npub mod added;\n"),
            ("src/added.rs", "pub fn added() {}\n"),
            ("image.bin", after),
            ("outside/note.txt", "after\n"),
            ("ignored.txt", "after\n"),
            ("closed.txt", "after\n"),
        ],
    )?;
    commit_all(root, "files and child");
    // Only the live checkout lacks these files. Both commits still have them.
    git(root, &["sparse-checkout", "set", "--cone", "src", "vendor"]);
    assert!(!root.join("outside/note.txt").exists());
    fs::write(root.join(".gitignore"), "ignored.txt\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(root.join("closed.txt"), fs::Permissions::from_mode(0o000))?;
    }
    Ok(directory)
}

#[tokio::test]
async fn stored_answers_match_every_fresh_change_page_after_restart() -> TestResult {
    check_change_pages(["old", "new"], Some(1)).await
}

#[tokio::test]
async fn stored_answers_leave_incomplete_binary_comparisons_uncached() -> TestResult {
    check_change_pages(["\0old", "\0new"], None).await
}

fn change_page(page: u64) -> rmcp::model::CallToolRequestParams {
    tool_request(
        "change",
        &json!({
            "from":"revision=baseline", "to":"revision=HEAD", "page":page, "max_results":1
        }),
    )
}

async fn fresh_change_pages(root: &std::path::Path) -> TestResult<Vec<Vec<u8>>> {
    let config = root.join("rift.toml");
    let settings = fs::read_to_string(&config)?;
    fs::write(
        &config,
        format!("{settings}\n[server.stored_answers]\nenabled = false\n"),
    )?;
    let (client, task) = served_root(root).await?;
    let mut fresh = Vec::new();
    let mut files = std::collections::BTreeSet::new();
    let mut symbol = false;
    let mut child = false;
    for page in 1_u64.. {
        let reply = client.call_tool(change_page(page)).await?;
        let body = reply
            .structured_content
            .as_ref()
            .ok_or_else(|| format!("{reply:?}"))?;
        assert_eq!(body["warnings"][0]["code"], "manifest_syntax", "{body}");
        fresh.push(serde_json::to_vec(&reply)?);
        if page > body["pages"].as_u64().ok_or("pages")? {
            assert_eq!(body["changes"], json!([]));
            break;
        }
        let row = &body["changes"][0];
        child |= row["submodule"]["path"] == "vendor/child";
        symbol |= row["symbol"].is_string();
        for side in [&row["before"], &row["after"]] {
            if let Some(path) = side["path"].as_str()
                && side["line"].is_null()
            {
                files.insert(path.to_owned());
            }
        }
    }
    assert!(
        symbol && child,
        "symbol={symbol}, child={child}, files={files:?}"
    );
    for name in [
        "image.bin",
        "old.txt",
        "new.txt",
        "src/lib.rs",
        "outside/note.txt",
        "ignored.txt",
        "closed.txt",
    ] {
        assert!(files.contains(name), "{name} missing from {files:?}");
    }
    client.cancel().await?;
    task.await?;
    assert!(!root.join(".git/.rift/cache").exists());
    fs::write(&config, settings)?;
    Ok(fresh)
}

async fn check_change_pages(contents: [&str; 2], expected_id: Option<i64>) -> TestResult {
    let directory = comparison_workspace(contents)?;
    let root = directory.path();
    let fresh = fresh_change_pages(root).await?;
    let cache = root.join(".git/.rift/cache");
    let (client, task) = served_root(root).await?;
    let first = client.call_tool(change_page(1)).await?;
    assert_eq!(serde_json::to_vec(&first)?, fresh[0]);
    client.cancel().await?;
    task.await?;
    let stored_id = || -> rusqlite::Result<Option<i64>> {
        rusqlite::Connection::open_with_flags(&cache, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?
            .query_row("SELECT max(id) FROM answers", [], |row| row.get(0))
    };
    assert_eq!(stored_id()?, expected_id);
    let (client, task) = served_root(root).await?;
    for (page, expected) in (1_u64..).zip(fresh) {
        let reply = client.call_tool(change_page(page)).await?;
        assert_eq!(serde_json::to_vec(&reply)?, expected, "page {page}");
    }
    assert_eq!(
        stored_id()?,
        expected_id,
        "reading more pages must not add another answer"
    );
    git(
        &root.join("vendor/child"),
        &["rm", "--cached", "-q", "child.py"],
    );
    let after = client.call_tool(change_page(1)).await?;
    let total = |reply: &rmcp::model::CallToolResult| {
        reply
            .structured_content
            .as_ref()
            .and_then(|body| body["total"].as_u64())
            .ok_or("total")
    };
    assert_eq!(total(&after)? + 1, total(&first)?);
    assert_eq!(stored_id()?, expected_id);
    client.cancel().await?;
    task.await?;
    Ok(())
}
#[tokio::test]
async fn stored_answers_search_reopens_change_with_paths_and_source() -> TestResult {
    let (directory, client, task) = served_change_workspace().await?;
    let root = directory.path();
    let first = call_retrying_acceptance(&client, change_page(1)).await?;
    assert_eq!(first["total"], 3);
    client.cancel().await?;
    task.await?;

    // A second comparison cannot read the removed declaration.
    hide_baseline_blob(root)?;
    let (client, task) = served_root(root).await?;
    let search = json!({
        "change": {"from":{"revision":"HEAD~1"}, "to":{"revision":"HEAD"}},
        "paths": {"include":["src/gone.rs"]}, "include":{"source":true}
    });
    let answer =
        call_retrying_acceptance(&client, tool_request("search_retrieval", &search)).await?;
    assert_eq!(results(&answer).len(), 1, "{answer}");
    let hit = &results(&answer)[0];
    assert_eq!(hit["source"], "pub fn gone() {}");
    assert_eq!(hit["change"]["kind"], "removed");
    assert_eq!(hit["line"], 1);
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn stored_answers_change_reopens_a_filtered_search() -> TestResult {
    let (directory, client, task) = served_change_workspace().await?;
    let root = directory.path();
    let search = json!({
        "change": {"from":{"revision":"baseline"}, "to":{"revision":"HEAD"}},
        "paths":{"include":["src/added.rs"]}
    });
    let first =
        call_retrying_acceptance(&client, tool_request("search_retrieval", &search)).await?;
    assert_eq!(results(&first).len(), 1, "{first}");
    assert!(results(&first)[0]["source"].is_null());
    client.cancel().await?;
    task.await?;

    hide_baseline_blob(root)?;
    let (client, task) = served_root(root).await?;
    let next = call_retrying_acceptance(&client, change_page(2)).await?;
    assert_eq!(next["total"], 3);
    assert_eq!(next["changes"][0]["kind"], "removed");
    client.cancel().await?;
    task.await?;
    Ok(())
}

fn hide_baseline_blob(root: &std::path::Path) -> TestResult {
    use rift_history::fixture::{loose_object, tree_id};
    let blob = tree_id(root, "baseline:src/gone.rs");
    fs::rename(loose_object(root, &blob), root.join(".git/held-blob"))?;
    Ok(())
}
