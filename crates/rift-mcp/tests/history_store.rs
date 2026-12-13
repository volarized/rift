//! Drives `symbols`'s history through a live rmcp client over a committed fixture
//! workspace: a timeline the history store answers once the background fill holds the
//! served commit, with each version's author and the file's move followed, and a second
//! worktree's server reading the store the first one filled.

use crate::hermetic_search;
use crate::workspace_client;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use rift_history::fixture::{commit_all, git, init};
use serde_json::{Value, json};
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

/// The history of the observed `travelled` identity.
async fn travelled_history(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> TestResult<Value> {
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
    assert_eq!(identity.as_str(), id);
    let structured = call_retrying_acceptance(
        client,
        tool_request("symbols", &json!({"fqdn": id, "include": ["history"]})),
    )
    .await?;
    let structured = structured["symbols"][0].clone();
    assert!(structured.get("outcome").is_none(), "{structured}");
    assert_eq!(structured["symbol"]["fqdn"], id);
    let repeated = call_retrying_acceptance(
        client,
        tool_request(
            "symbols",
            &json!({"fqdn": id, "include": ["history"], "revision": structured["revision"]}),
        ),
    )
    .await?;
    let repeated = repeated["symbols"][0].clone();
    assert!(repeated.get("outcome").is_none(), "{repeated}");
    assert_eq!(repeated["symbol"]["fqdn"], id);
    assert_eq!(repeated["revision"], structured["revision"]);
    structured
        .get("history")
        .cloned()
        .ok_or_else(|| "the requested history is present".into())
}

/// Waits for the fixture's two committed changes to reach the history store.
async fn filled_history(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> TestResult<Value> {
    let deadline = tokio::time::Instant::now() + FILL_WAIT_MAX;
    loop {
        let history = travelled_history(client).await?;
        if history["edges"].as_array().is_some_and(|edges| {
            edges
                .iter()
                .filter(|edge| edge.get("commit").is_some())
                .count()
                == 2
        }) {
            return Ok(history);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("the history never listed both fixture commits: {history}").into());
        }
        tokio::time::sleep(FILL_POLL).await;
    }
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

/// #751: search exposes the same commit timeline as `symbols`.
async fn assert_history_queries(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    history: &Value,
) -> TestResult {
    let id = history["symbol"]
        .as_str()
        .ok_or("history names its symbol")?;
    let edges = history["edges"].as_array().ok_or("history carries edges")?;
    for (edge, predicate) in [
        ("introduced_in", "introducedIn"),
        ("changed_in", "changedIn"),
        ("removed_in", "removedIn"),
    ] {
        let expected: BTreeSet<_> = edges
            .iter()
            .filter(|entry| entry["edge"] == edge)
            .filter_map(|entry| entry["commit"]["revision"].as_str())
            .collect();
        for selection in [format!("<{id}>"), "?symbol".to_owned()] {
            let text = format!(
                "SELECT ?revision {{ {selection} :{predicate} ?revision . ?revision a :Revision }}"
            );
            let request = tool_request("search", &json!({"query": text, "max_results": 100}));
            let answer = call_retrying_acceptance(client, request).await?;
            assert_eq!(answer["answer"]["result"], "bindings", "{answer}");
            let rows = answer["answer"]["bindings"]
                .as_array()
                .ok_or("history query returns bindings")?;
            let actual: BTreeSet<_> = rows
                .iter()
                .filter_map(|row| row["revision"]["value"].as_str())
                .collect();
            assert!(expected.is_subset(&actual), "{expected:?}: {answer}");
            if selection != "?symbol" {
                assert_eq!(actual, expected, "{answer}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_symbol_history_answers_from_the_store_with_authors_across_a_move() -> TestResult {
    let directory = tempfile::tempdir()?;
    moved_workspace(directory.path())?;
    let (client, _server_task) = served_root(directory.path()).await?;

    let history = filled_history(&client).await?;

    assert_history_queries(&client, &history).await?;

    let (commits, co_changes): (Vec<&Value>, Vec<&Value>) = history["edges"]
        .as_array()
        .ok_or("edges is an array")?
        .iter()
        .partition(|edge| edge.get("commit").is_some());
    assert!(
        co_changes.iter().all(|edge| edge["edge"] == "co_changes"
            && edge["symbol"]
                .as_str()
                .is_some_and(|symbol| symbol.starts_with("rift://symbol/local/~/toml/"))),
        "only the fixture's TOML documents change with it: {history}"
    );
    let edges: Vec<(String, String)> = commits
        .iter()
        .map(|edge| {
            (
                edge["edge"].as_str().unwrap_or_default().to_owned(),
                edge["commit"]["path"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect();
    let expected = [
        ("renamed_from", "after.rs"),
        ("changed_in", "before.rs"),
        ("introduced_in", "before.rs"),
    ]
    .map(|(edge, path)| (edge.to_owned(), path.to_owned()));
    assert_eq!(edges, expected, "{history}");
    for edge in commits {
        assert_eq!(
            edge["commit"]["author"],
            json!({"name": "Rift Fixture", "email": "fixture@rift.invalid"}),
            "{edge}"
        );
    }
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
    filled_history(&first).await?;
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
    let history = travelled_history(&second).await?;

    let commits = history["edges"].as_array().map(|edges| {
        edges
            .iter()
            .filter(|edge| edge.get("commit").is_some())
            .count()
    });
    assert_eq!(commits, Some(3), "{history}");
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
