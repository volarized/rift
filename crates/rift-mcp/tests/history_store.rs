//! Drives symbol history queries through a live rmcp client over a committed fixture
//! workspace: a timeline the history store answers once the background fill holds the
//! served commit, with the file's move followed, and a second worktree's server reading
//! the store the first one filled.

use crate::hermetic_search;
use crate::workspace_client;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use rift_history::fixture::{commit_all, git, init};
use serde_json::json;
use workspace_client::{
    TestResult, call_retrying_acceptance, search_after_population, served_root, tool_request,
};

/// How long a test waits for the background fill of a few fixture commits.
const FILL_WAIT_MAX: Duration = Duration::from_secs(30);

/// The poll interval a test asks again at while the store lags.
const FILL_POLL: Duration = Duration::from_millis(50);

/// Three commits: `travelled` introduced in `before.rs`, its body grown, then the
/// file moved to `after.rs` without a byte changed.
fn moved_workspace(root: &Path) -> TestResult {
    fs::write(root.join("rift.toml"), hermetic_search::HERMETIC_TABLES)?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='history_fixture'\nversion='0.1.0'\nedition='2024'\n\
         [lib]\npath='before.rs'\n",
    )?;
    fs::write(root.join("before.rs"), "pub fn travelled() {}\n")?;
    init(root);
    commit_all(root, "introduce travelled");
    fs::write(
        root.join("before.rs"),
        "pub fn travelled() { let _grown = 1; }\n",
    )?;
    commit_all(root, "grow travelled");
    git(root, &["mv", "before.rs", "after.rs"]);
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='history_fixture'\nversion='0.1.0'\nedition='2024'\n\
         [lib]\npath='after.rs'\n",
    )?;
    commit_all(root, "move travelled");
    Ok(())
}

/// The identity of the observed `travelled` declaration.
async fn travelled_identity(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> TestResult<String> {
    let search = search_after_population(
        client,
        &json!({"query": "travelled", "target": "symbol", "include": {"source": true}}),
    )
    .await?;
    let mut rows = search["results"]
        .as_array()
        .ok_or("search results are an array")?
        .iter()
        .filter(|row| {
            row["hit"]["symbol"]["name"] == "travelled"
                && row["hit"]["symbol"]["language"] == "rust"
                && row["path"] == "after.rs"
        });
    let row = rows
        .next()
        .ok_or("the original travelled declaration is present")?;
    assert!(rows.next().is_none(), "travelled is unique: {search}");
    assert_eq!(row["hit"]["symbol"]["kind"], "function");
    let id = row["hit"]["symbol"]["fqdn"]
        .as_str()
        .ok_or("travelled has an established identity")?;
    let identity = rift_protocol::identity::SymbolFqdn::parse(id)?;
    assert!(matches!(
        identity.namespace(),
        rift_protocol::identity::SymbolNamespace::Local
    ));
    Ok(rift_analysis::PackageAnalyzer::owner_address(&identity)?.to_string())
}

/// The revisions each history predicate of `id` names.
type Timeline = Vec<(&'static str, BTreeSet<String>)>;

/// The bindings of a history query once the store answers it: a history query over an
/// incomplete store answers unavailable, as a caller sees while the background fill lags.
async fn settled_bindings(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    text: &str,
) -> TestResult<Vec<serde_json::Value>> {
    let deadline = tokio::time::Instant::now() + FILL_WAIT_MAX;
    let request = tool_request("search", &json!({"query": text, "max_results": 100}));
    loop {
        let answer = call_retrying_acceptance(client, request.clone()).await?;
        if let Some(bindings) = answer["answer"]["bindings"].as_array() {
            return Ok(bindings.clone());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("the history never answered: {answer}").into());
        }
        tokio::time::sleep(FILL_POLL).await;
    }
}

/// Reads the timeline of `id` once the store answers it complete.
async fn complete_history(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    id: &str,
) -> TestResult<Timeline> {
    let mut timeline = Vec::new();
    for predicate in ["introducedIn", "changedIn", "removedIn"] {
        let text =
            format!("SELECT ?revision {{ <{id}> :{predicate} ?revision . ?revision a :Revision }}");
        let revisions = settled_bindings(client, &text)
            .await?
            .iter()
            .filter_map(|row| row["revision"]["value"].as_str())
            .map(str::to_owned)
            .collect();
        timeline.push((predicate, revisions));
    }
    Ok(timeline)
}

/// The SQLite databases one state folder holds. The history tables live in the
/// repository index, so a repository's common Git directory holds one `index` file.
fn store_files(folder: &Path) -> Vec<String> {
    fs::read_dir(folder)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| {
                    let database = Path::new(name)
                        .extension()
                        .is_some_and(|extension| extension == "db");
                    name == "index" || (name.starts_with("store-") && database)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The `travelled` timeline: introduced and grown in `before.rs`, then moved to
/// `after.rs` without a change, so the move adds no version.
fn assert_travelled_timeline(timeline: &Timeline) {
    let counts = timeline
        .iter()
        .map(|(predicate, revisions)| (*predicate, revisions.len()))
        .collect::<Vec<_>>();
    assert_eq!(
        counts,
        [("introducedIn", 1), ("changedIn", 1), ("removedIn", 0)],
        "{timeline:?}"
    );
}

#[tokio::test]
async fn a_symbol_history_answers_from_the_store_across_a_move() -> TestResult {
    let directory = tempfile::tempdir()?;
    moved_workspace(directory.path())?;
    let (client, _server_task) = served_root(directory.path()).await?;

    let id = travelled_identity(&client).await?;
    assert_travelled_timeline(&complete_history(&client, &id).await?);
    assert_eq!(store_files(&directory.path().join(".git/.rift")).len(), 1);
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_second_worktree_reads_the_store_the_first_filled() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    moved_workspace(root)?;
    let (first, _first_task) = served_root(root).await?;
    let id = travelled_identity(&first).await?;
    complete_history(&first, &id).await?;
    let others = tempfile::tempdir()?;
    let linked = others.path().join("linked");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            &linked.display().to_string(),
            "HEAD",
        ],
    );

    let (second, _second_task) = served_root(&linked).await?;
    let id = travelled_identity(&second).await?;
    assert_travelled_timeline(&complete_history(&second, &id).await?);
    assert_eq!(
        store_files(&root.join(".git/.rift")).len(),
        1,
        "one store per repository"
    );
    assert!(store_files(&linked.join(".rift")).is_empty());
    first.cancel().await?;
    second.cancel().await?;
    Ok(())
}
