//! Reads commit timelines, authors, moved paths and co-changed symbols through served
//! search queries. A second worktree reads the repository store filled by the first server.

use crate::hermetic_search;
use crate::workspace_client;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use rift_history::fixture::{commit_all, git, init};
use serde_json::{Value, json};
use workspace_client::{
    TestResult, call_retrying_acceptance, search_after_population, served_root,
    served_root_unsettled, tool_request,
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

/// The context of the main worktree, which every call names so one written for a single
/// checkout keeps reading once a linked worktree exists.
const MAIN: &str = "worktree=.";

/// The identity of the Rust declaration `name` observed in `path`, after `symbols` answers
/// it the same at the revision its first answer pinned.
async fn identity(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    context: &str,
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
    let identity = rift_protocol::identity::SymbolAddress::parse(id)?;
    assert_eq!(identity.as_str(), id);
    let mut request = workspace_client::symbol_request(id)?;
    request["context"] = json!(context);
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
        name
    );
    let repeated = call_retrying_acceptance(client, tool_request("symbols", &request)).await?;
    assert_eq!(repeated["revision"], candidates["revision"]);
    assert_eq!(repeated["symbols"], candidates["symbols"]);
    Ok(id.to_owned())
}

/// Each commit that names `travelled`: revision, message, author, and one row per changed
/// path.
const TRAVELLED_COMMITS: &str = "SELECT ?revision ?message ?name ?email ?path { SERVICE :search { ?hit :query 'travelled'; :target 'commit'; :hit ?entry . ?entry :commit ?commit . ?commit :revision ?revision; :message ?message; :author ?author; :paths ?paths . ?author :name ?name; :email ?email . ?paths :value ?path } } ORDER BY ?message ?path";

/// The distinct revisions `rows` name.
fn revisions(rows: &[Value]) -> BTreeSet<&str> {
    rows.iter()
        .filter_map(|row| row["revision"]["value"].as_str())
        .collect()
}

/// The bindings of a history query once `settled` accepts them, which happens when the
/// background fill holds the served commits.
async fn settled_bindings(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    context: &str,
    text: &str,
    settled: impl Fn(&[Value]) -> bool,
) -> TestResult<Vec<Value>> {
    let deadline = tokio::time::Instant::now() + FILL_WAIT_MAX;
    let request = tool_request(
        "search",
        &json!({"query": text, "max_results": 100, "context": context}),
    );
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

/// The `travelled` commit rows once the store holds the fixture's three commits.
async fn travelled_commits(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    context: &str,
) -> TestResult<Vec<Value>> {
    settled_bindings(client, context, TRAVELLED_COMMITS, |rows| {
        revisions(rows).len() == 3
    })
    .await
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

/// History predicates of `id` agree with the stored commit revisions: introduced and grown
/// in `before.rs`, then moved to `after.rs` without a change, so the move adds no version.
async fn assert_history_queries(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    context: &str,
    id: &str,
    commits: &[Value],
) -> TestResult {
    for (predicate, message) in [
        ("introducedIn", Some("introduce travelled\n")),
        ("changedIn", Some("grow travelled\n")),
        ("removedIn", None),
    ] {
        let expected = commits
            .iter()
            .filter(|row| row["message"]["value"].as_str() == message)
            .filter_map(|row| row["revision"]["value"].as_str())
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        for selection in [format!("<{id}>"), "?symbol".to_owned()] {
            let text = format!(
                "SELECT ?revision {{ {selection} :{predicate} ?revision . ?revision a :Revision }}"
            );
            let bindings = settled_bindings(client, context, &text, |rows| {
                let actual = revisions(rows);
                expected
                    .iter()
                    .all(|revision| actual.contains(revision.as_str()))
            })
            .await?;
            if selection != "?symbol" {
                let actual = revisions(&bindings)
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<BTreeSet<_>>();
                assert_eq!(actual, expected, "{bindings:?}");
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

    let id = identity(&client, MAIN, "travelled", "after.rs").await?;
    let commits = travelled_commits(&client, MAIN).await?;
    assert_history_queries(&client, MAIN, &id, &commits).await?;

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
        "{commits:?}"
    );
    for row in &commits {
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
    let id = identity(&first, MAIN, "travelled", "after.rs").await?;
    let commits = travelled_commits(&first, MAIN).await?;
    assert_history_queries(&first, MAIN, &id, &commits).await?;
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

    let (second, _second_task) = served_root_unsettled(&linked).await?;
    workspace_client::await_worktree_ready(&second, "worktree=linked").await?;
    let id = identity(&second, "worktree=linked", "travelled", "after.rs").await?;
    let shared = settled_bindings(&second, "worktree=linked", TRAVELLED_COMMITS, |_| true).await?;
    assert_eq!(
        revisions(&shared).len(),
        3,
        "the shared store retains all fixture commits: {shared:?}"
    );
    assert_history_queries(&second, "worktree=linked", &id, &commits).await?;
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

    let paired = identity(&client, MAIN, "paired", "src/lib.rs").await?;
    let partner = identity(&client, MAIN, "partner", "src/lib.rs").await?;
    let text = format!(
        "SELECT ?other ?count {{ <{paired}> :coChanges ?other {{| :commitCount ?count |}} }}"
    );
    let partnered = |row: &&serde_json::Value| row["other"]["value"] == partner.as_str();
    let counts = settled_bindings(&client, MAIN, &text, |rows| {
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
