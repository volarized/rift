//! Reads commit timelines, authors and moved paths through served search queries.
//! A second worktree reads the repository store filled by the first server.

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
    let name = "travelled";
    let path = "after.rs";
    let search = search_after_population(
        client,
        &json!({"query": name, "target": "symbol", "include": {"source": true}}),
    )
    .await?;
    let mut rows = search["results"]
        .as_array()
        .ok_or("search results are an array")?
        .iter()
        .filter(|row| {
            row["hit"]["symbol"]["name"] == name
                && row["hit"]["symbol"]["language"] == "rust"
                && row["path"] == path
        });
    let row = rows.next().ok_or("the declaration is present")?;
    assert!(rows.next().is_none(), "{name} is unique: {search}");
    assert_eq!(row["hit"]["symbol"]["kind"], "function");
    let id = row["hit"]["symbol"]["fqdn"]
        .as_str()
        .ok_or("travelled has an established identity")?;
    let identity = rift_protocol::identity::SymbolAddress::parse(id)?;
    assert_eq!(identity.as_str(), id);
    let request = workspace_client::symbol_request(id)?;
    let candidates = call_retrying_acceptance(client, tool_request("symbols", &request)).await?;
    let source = candidates["symbols"][0]["candidates"][0]["sources"][0]["uri"]
        .as_str()
        .ok_or("local source identity")?;
    assert_eq!(
        rift_protocol::identity::SourceAddress::parse(source)?.namespace(),
        rift_protocol::identity::SourceNamespace::Local
    );

    assert_eq!(
        candidates["symbols"][0]["candidates"][0]["symbol"]["name"],
        "travelled"
    );
    let mut pinned = request;
    pinned["revision"] = candidates["revision"].clone();
    let repeated = call_retrying_acceptance(client, tool_request("symbols", &pinned)).await?;
    assert_eq!(repeated["revision"], candidates["revision"]);
    assert_eq!(repeated["symbols"], candidates["symbols"]);
    let text = "SELECT ?revision ?message ?name ?email ?path { SERVICE :search { ?hit :query 'travelled'; :target 'commit'; :hit ?entry . ?entry :commit ?commit . ?commit :revision ?revision; :message ?message; :author ?author; :paths ?paths . ?author :name ?name; :email ?email . ?paths :value ?path } } ORDER BY ?message ?path";
    let commits = call_retrying_acceptance(
        client,
        tool_request("search", &json!({"query":text,"max_results":100})),
    )
    .await?;
    let mut events = serde_json::Map::new();
    for predicate in ["introducedIn", "changedIn", "removedIn"] {
        let query =
            format!("SELECT ?revision {{ <{id}> :{predicate} ?revision . ?revision a :Revision }}");
        let answer = call_retrying_acceptance(
            client,
            tool_request("search", &json!({"query":query,"max_results":100})),
        )
        .await?;
        events.insert(predicate.into(), answer["answer"]["bindings"].clone());
    }
    Ok(json!({"symbol":id,"commits":commits["answer"]["bindings"],"events":events}))
}

/// Waits until search establishes the fixture's three commits and symbol timeline.
async fn complete_history(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> TestResult<Value> {
    let deadline = tokio::time::Instant::now() + FILL_WAIT_MAX;
    loop {
        let history = travelled_history(client).await?;
        if history["events"]["introducedIn"]
            .as_array()
            .is_some_and(|rows| rows.len() == 1)
            && history["events"]["changedIn"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1)
            && history["commits"].as_array().is_some_and(|rows| {
                rows.iter()
                    .filter_map(|row| row["revision"]["value"].as_str())
                    .collect::<BTreeSet<_>>()
                    .len()
                    == 3
            })
        {
            return Ok(history);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "the history store did not establish the fixture commits: {history}"
            )
            .into());
        }
        tokio::time::sleep(FILL_POLL).await;
    }
}

/// Two commits that each change both `paired` and `partner` in `lib.rs`.
fn paired_workspace(root: &Path) -> TestResult {
    fs::write(root.join("rift.toml"), hermetic_search::HERMETIC_TABLES)?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='history_fixture'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::create_dir(root.join("src"))?;
    fs::write(
        root.join("src/lib.rs"),
        "pub fn paired() {}\npub fn partner() {}\n",
    )?;
    init(root);
    commit_all(root, "introduce the pair");
    fs::write(
        root.join("src/lib.rs"),
        "pub fn paired() { let _grown = 1; }\npub fn partner() { let _grown = 2; }\n",
    )?;
    commit_all(root, "grow the pair");
    Ok(())
}

/// The identity of the Rust declaration `name` observed in `path`.
async fn identity(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &str,
    path: &str,
) -> TestResult<String> {
    let search = search_after_population(
        client,
        &json!({"query": name, "target": "symbol", "include": {"source": true}}),
    )
    .await?;
    let mut rows = search["results"]
        .as_array()
        .ok_or("search results are an array")?
        .iter()
        .filter(|row| {
            row["hit"]["symbol"]["name"] == name
                && row["hit"]["symbol"]["language"] == "rust"
                && row["path"] == path
        });
    let row = rows.next().ok_or("the declaration is present")?;
    assert!(rows.next().is_none(), "{name} is unique: {search}");
    assert_eq!(row["hit"]["symbol"]["kind"], "function");
    let id = row["hit"]["symbol"]["fqdn"]
        .as_str()
        .ok_or("travelled has an established identity")?;
    rift_protocol::identity::SymbolAddress::parse(id)?;
    Ok(id.to_owned())
}

/// The bindings of a history query once `settled` accepts them, which happens when the
/// background fill holds the served commits.
async fn settled_bindings(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    text: &str,
    settled: impl Fn(&[serde_json::Value]) -> bool,
) -> TestResult<Vec<serde_json::Value>> {
    let deadline = tokio::time::Instant::now() + FILL_WAIT_MAX;
    let request = tool_request("search", &json!({"query": text, "max_results": 100}));
    loop {
        let answer = call_retrying_acceptance(client, request.clone()).await?;
        if let Some(bindings) = answer["answer"]["bindings"].as_array()
            && settled(bindings)
        {
            return Ok(bindings.clone());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("the history never answered: {answer}").into());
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

/// History predicates agree with the stored commit revisions.
async fn assert_history_queries(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    history: &Value,
) -> TestResult {
    let id = history["symbol"]
        .as_str()
        .ok_or("history names its symbol")?;
    let commits = history["commits"].as_array().ok_or("commit rows")?;
    for (predicate, message) in [
        ("introducedIn", Some("introduce travelled\n")),
        ("changedIn", Some("grow travelled\n")),
        ("removedIn", None),
    ] {
        let expected = commits
            .iter()
            .filter(|row| row["message"]["value"].as_str() == message)
            .filter_map(|row| row["revision"]["value"].as_str())
            .map(|revision| format!("rift://revision/git/{revision}"))
            .collect::<BTreeSet<_>>();
        for selection in [format!("<{id}>"), "?symbol".to_owned()] {
            let text = format!(
                "SELECT ?revision {{ {selection} :{predicate} ?revision . ?revision a :Revision }}"
            );
            let answer = call_retrying_acceptance(
                client,
                tool_request("search", &json!({"query":text,"max_results":100})),
            )
            .await?;
            assert_eq!(answer["answer"]["result"], "bindings", "{answer}");
            let actual = answer["answer"]["bindings"]
                .as_array()
                .ok_or("history bindings")?
                .iter()
                .filter_map(|row| row["revision"]["value"].as_str())
                .map(str::to_owned)
                .collect::<BTreeSet<_>>();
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

    let history = complete_history(&client).await?;

    assert_history_queries(&client, &history).await?;

    let commits = history["commits"].as_array().ok_or("commit rows")?;
    let paths = commits
        .iter()
        .map(|row| {
            (
                row["message"]["value"].as_str().unwrap_or_default(),
                row["path"]["value"].as_str().unwrap_or_default(),
            )
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        paths,
        BTreeSet::from([
            ("grow travelled\n", "before.rs"),
            ("introduce travelled\n", "before.rs"),
            ("introduce travelled\n", "Cargo.toml"),
            ("introduce travelled\n", "rift.toml"),
            ("move travelled\n", "after.rs"),
            ("move travelled\n", "before.rs"),
            ("move travelled\n", "Cargo.toml"),
        ]),
        "{history}"
    );
    for row in commits {
        assert_eq!(row["name"]["value"], "Rift Fixture", "{row}");
        assert_eq!(row["email"]["value"], "fixture@rift.invalid", "{row}");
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
    complete_history(&first).await?;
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

    let revisions = history["commits"]
        .as_array()
        .ok_or("commit rows")?
        .iter()
        .filter_map(|row| row["revision"]["value"].as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        revisions.len(),
        3,
        "the shared store retains all fixture commits: {history}"
    );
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

#[tokio::test]
async fn co_changed_symbols_answer_with_their_shared_commit_count() -> TestResult {
    let directory = tempfile::tempdir()?;
    paired_workspace(directory.path())?;
    let (client, _server_task) = served_root(directory.path()).await?;

    let paired = identity(&client, "paired", "src/lib.rs").await?;
    let partner = identity(&client, "partner", "src/lib.rs").await?;
    let text = format!(
        "SELECT ?other ?count {{ <{paired}> :coChanges ?other {{| :commitCount ?count |}} }}"
    );
    let partnered = |row: &&serde_json::Value| row["other"]["value"] == partner.as_str();
    let counts = settled_bindings(&client, &text, |rows| {
        rows.iter().any(|row| partnered(&row))
    })
    .await?
    .iter()
    .filter(partnered)
    .map(|row| row["count"]["value"].clone())
    .collect::<Vec<_>>();
    assert_eq!(counts, [json!("2")], "both commits changed both functions");
    client.cancel().await?;
    Ok(())
}
