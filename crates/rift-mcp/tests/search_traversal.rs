//! Drives `search`'s `traversal` block through a live rmcp client over a fixture workspace:
//! a callers walk, an indirect-caller walk, a path query, a hit reached both lexically and
//! by the walk, outgoing walks through call hierarchy, the refusals a walk with no edge
//! source draws, the warnings a walk logs when an engine could not answer in full, and
//! the changed files a publication hands the engines.
//!
//! A configured language engine resolves the references and calls the walk follows. Most
//! fixtures select the embedded `ty` engine over a Python workspace: no external process,
//! and the same lane a real read uses. Fake `sh` engines script the answers a real engine
//! gives while it loads or after an edit, and two suites drive rust-analyzer and
//! typescript-language-server themselves under `RIFT_ENGINE_LIVE`.

#[cfg(unix)]
use crate::fake_engine;
#[path = "graph_query/mod.rs"]
mod graph_query;

#[cfg(unix)]
use crate::announced_work;
use crate::global_api;
use crate::live_engine_gate;
use crate::python_runtime_environment;
#[cfg(unix)]
use crate::typescript_install;
use crate::workspace_client;

use rift_protocol::error::{ErrorCode, RetryDirective};
use serde_json::{Value, json};
use workspace_client::{
    ReadDiagnostics, TestResult, call_retrying_acceptance, captured_seed, failed_call,
    populated_answer, served_workspace, tool_request,
};

/// `root` calls `branch_a` and `branch_b`, each of which calls `leaf`:
///
/// ```text
/// root --calls--> branch_a --calls--> leaf
/// root --calls--> branch_b --calls--> leaf
/// ```
const GRAPH_METADATA: &str = "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['graph']\n";
const OUTGOING_METADATA: &str = "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['graph','extra']\n";
const RUST_LIBRARY: &str =
    "[package]\nname='walk_fixture'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n";

const CALL_GRAPH_FILES: &[(&str, &str)] = &[
    ("pyproject.toml", GRAPH_METADATA),
    (
        "graph.py",
        "def leaf() -> int:\n    return 1\n\n\
     def branch_a() -> int:\n    return leaf()\n\n\
     def branch_b() -> int:\n    return leaf()\n\n\
     def root() -> int:\n    return branch_a() + branch_b()\n",
    ),
];

/// The engine that resolves this workspace's references, embedded in the binary.
const ENGINE: &str = "\
[languages.python.lsp]\nembedded = \"ty\"\n\
retry = { attempts = 2, delay = \"1ms\", delay_limit = \"1ms\" }\n";

/// A workspace with no configured engine, so no lane resolves a reference in it.
const ENGINELESS_FILES: &[(&str, &str)] = &[
    ("Cargo.toml", RUST_LIBRARY),
    ("lib.rs", "pub fn beacon() {}\n"),
];

#[tokio::test]
async fn search_traversal_neighbors_depth_one_reaches_the_direct_callers() -> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(ENGINE.to_owned())).await?;

    let structured = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({ "traversal": { "seed": captured_seed(&client, "leaf", "graph.py").await?, "kinds": ["calls"] } }),
        ),
    )
    .await?;

    let reached = symbol_names(&structured);
    assert_eq!(
        reached,
        ["branch_a", "branch_b"],
        "a walk with no explicit depth reaches exactly leaf's direct callers: {structured}"
    );
    for hit in results(&structured) {
        assert_eq!(hit["distance"], json!(1), "{hit}");
        assert_eq!(
            hit["traversal_path"].as_array().map(Vec::len),
            Some(1),
            "{hit}"
        );
        assert!(
            hit["matched_by"]
                .as_array()
                .is_some_and(|matched| matched.contains(&json!("edge"))),
            "{hit}"
        );
    }

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn search_traversal_impact_incoming_depth_two_reaches_every_caller() -> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(ENGINE.to_owned())).await?;

    let structured = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": {
                    "seed": captured_seed(&client, "leaf", "graph.py").await?,
                    "direction": "in",
                    "kinds": ["calls"],
                    "depth": 2
                }
            }),
        ),
    )
    .await?;

    let reached = symbol_names(&structured);
    assert_eq!(
        reached,
        ["branch_a", "branch_b", "root"],
        "an incoming walk from leaf reaches both direct callers and root, its indirect one: \
         {structured}"
    );
    let root_hit = results(&structured)
        .into_iter()
        .find(|hit| hit["hit"]["symbol"]["name"] == json!("root"))
        .ok_or("root must be a hit")?;
    assert_eq!(
        root_hit["distance"],
        json!(2),
        "root reaches leaf through one intermediate caller: {root_hit}"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn search_traversal_to_keeps_only_the_path_query_target() -> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(ENGINE.to_owned())).await?;

    let structured = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": {
                    "seed": captured_seed(&client, "leaf", "graph.py").await?,
                    "depth": 2,
                    "to": captured_seed(&client, "root", "graph.py").await?
                }
            }),
        ),
    )
    .await?;

    let reached = results(&structured);
    assert_eq!(reached.len(), 1, "{structured}");
    assert_eq!(reached[0]["hit"]["symbol"]["name"], json!("root"));
    assert_eq!(
        reached[0]["distance"],
        json!(2),
        "root's shortest path from leaf is two hops: {structured}"
    );

    client.cancel().await?;
    Ok(())
}

/// A hit both `query` and `traversal` reach carries every field either lane placed: the
/// lexical `matched_by` entry stays beside the traversal's, and the hit keeps its walked path.
#[tokio::test]
async fn search_query_and_traversal_merge_carry_both_matched_by_entries_and_the_walked_path()
-> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(ENGINE.to_owned())).await?;

    let structured = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "query": "branch_a",
                "target": "symbol",
                "traversal": { "seed": captured_seed(&client, "leaf", "graph.py").await? }
            }),
        ),
    )
    .await?;

    let hit = results(&structured)
        .into_iter()
        .find(|hit| hit["hit"]["symbol"]["name"] == json!("branch_a"))
        .ok_or("branch_a must be a hit")?;
    let matched_by = hit["matched_by"]
        .as_array()
        .ok_or("matched_by must be an array")?;
    assert!(matched_by.contains(&json!("name")), "{hit}");
    assert!(matched_by.contains(&json!("edge")), "{hit}");
    assert_eq!(
        hit["traversal_path"].as_array().map(Vec::len),
        Some(1),
        "{hit}"
    );

    client.cancel().await?;
    Ok(())
}

/// The engine lane resolves references alone, so an `implements` asked for beside them has
/// no lane. The server logs the missing coverage and serves the available hits.
#[tokio::test]
async fn search_traversal_over_an_unproduced_kind_serves_the_coverage_warning() -> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(ENGINE.to_owned())).await?;

    let (structured, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": {
                    "seed": captured_seed(&client, "leaf", "graph.py").await?,
                    "kinds": ["implements", "references"]
                }
            }),
        ),
    ))
    .await?;

    assert_eq!(symbol_names(&structured), ["branch_a", "branch_b"]);

    assert_eq!(warnings.len(), 1, "{structured}");
    assert_eq!(
        warnings[0]["code"],
        json!("edge_coverage_missing"),
        "{structured}"
    );
    assert_eq!(warnings[0]["kinds"], json!(["implements"]), "{structured}");

    client.cancel().await?;
    Ok(())
}

/// A kinds list naming no kind the engine lane populates leaves the walk no edge source
/// at all, so the read refuses instead of answering an empty page.
#[tokio::test]
async fn search_traversal_over_only_unproduced_kinds_refuses() -> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(ENGINE.to_owned())).await?;

    let code = refusal_code(
        &client,
        &json!({"traversal": {"seed": captured_seed(&client, "leaf", "graph.py").await?, "kinds": ["implements"]}}),
    )
    .await?;

    assert_eq!(code, ErrorCode::CapabilityUnavailable);

    client.cancel().await?;
    Ok(())
}

/// The same walk narrowed to the produced kind logs no coverage warning.
#[tokio::test]
async fn search_traversal_over_a_produced_kind_serves_no_coverage_warning() -> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(ENGINE.to_owned())).await?;

    let (structured, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": {
                    "seed": captured_seed(&client, "leaf", "graph.py").await?,
                    "kinds": ["references"]
                }
            }),
        ),
    ))
    .await?;

    assert_eq!(symbol_names(&structured), ["branch_a", "branch_b"]);
    assert!(
        warnings.is_empty(),
        "a walk the engine lane covers carries no warning: {structured}"
    );

    client.cancel().await?;
    Ok(())
}

/// A walk names its starting declaration through `seed`, so a request naming none refuses.
#[tokio::test]
async fn search_traversal_without_a_seed_refuses() -> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(ENGINE.to_owned())).await?;

    let code = refusal_code(&client, &json!({"traversal": {"direction": "in"}})).await?;

    assert_eq!(code, ErrorCode::InvalidRequest);

    client.cancel().await?;
    Ok(())
}

/// No configured engine serves Rust in this workspace, so nothing resolves a reference for
/// the seed and the walk has no edge source at all.
#[tokio::test]
async fn search_traversal_without_an_engine_refuses_capability_unavailable() -> TestResult {
    let (_directory, client, _server_task) = served_workspace(ENGINELESS_FILES, None).await?;

    let code = refusal_code(
        &client,
        &json!({"traversal": {"seed": captured_seed(&client, "beacon", "lib.rs").await?}}),
    )
    .await?;

    assert_eq!(code, ErrorCode::CapabilityUnavailable);

    client.cancel().await?;
    Ok(())
}

/// The walk from a comparison's changed declarations is not served, so a walk beside one
/// refuses.
#[tokio::test]
async fn search_traversal_beside_a_change_refuses_capability_unavailable() -> TestResult {
    let (_directory, client, _server_task) = served_workspace(ENGINELESS_FILES, None).await?;

    let code = refusal_code(
        &client,
        &json!({
            "change": {"from": {"revision": "baseline"}},
            "traversal": {"seed": captured_seed(&client, "beacon", "lib.rs").await?}
        }),
    )
    .await?;

    assert_eq!(code, ErrorCode::CapabilityUnavailable);

    client.cancel().await?;
    Ok(())
}

/// A `sh` engine that answers `initialize`, announces work it never ends, and
/// answers every later request with no location, so the session reads analyzing on
/// every attempt. Each start appends one line to the file its first argument names.
#[cfg(unix)]
const ANALYZING_ENGINE: &str = r#"echo start >> "$1"
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}' ;;
    *'"id":'*) frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}" ;;
  esac
done
"#;

/// An incoming walk whose engine still reads analyzing when its wait is
/// spent answers with `engine_analysis_unavailable` and keeps the session, as an outgoing
/// walk does: every later walk meets the same engine process instead of starting a
/// replacement.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_past_the_readiness_timeout_warns_and_keeps_the_engine() -> TestResult {
    incoming_walks_past_the_readiness_timeout(ANALYZING_ENGINE, "")
        .await
        .map(drop)
}

/// A `sh` engine that reads analyzing on every attempt, as [`ANALYZING_ENGINE`] does,
/// answers the first request after each document it opens at once, and holds its answer to
/// the next one until the walk closes that document. It appends `held` to the file its
/// first argument names when it holds a request, `released` when it answers the held one,
/// and `start` when it starts.
///
/// A walk's retry therefore gets no answer while the walk waits for one: the walk ends it
/// only by abandoning it at its deadline, and the engine answers it after the walk has
/// closed its document, so the next exchange on the session reads that late answer.
#[cfg(unix)]
const HELD_RETRY_ENGINE: &str = r#"echo start >> "$1"
asked=0
held=
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}' ;;
    *'"method":"textDocument/didOpen"'*)
      asked=0 ;;
    *'"method":"textDocument/didClose"'*)
      asked=0
      if [ -n "$held" ]; then
        echo released >> "$1"
        frame "{\"jsonrpc\":\"2.0\",\"id\":$held,\"result\":[]}"
        held=
      fi ;;
    *'"id":'*)
      asked=$((asked + 1))
      if [ "$asked" -eq 2 ]; then
        echo held >> "$1"
        held=$id
      else
        frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}"
      fi ;;
  esac
done
"#;

/// The retry table the held-retry suite gives its engine: the wait after an answer is
/// 1 ms, so a walk sends its retry as soon as the running engine answers its first
/// attempt, and no longer wait decides whether that retry still fits before the walk's
/// deadline.
#[cfg(unix)]
const IMMEDIATE_RETRY: &str = "retry = { delay = \"1ms\", delay_limit = \"1ms\" }\n";

/// A retry still in flight when an incoming walk's wait is spent is abandoned there: the
/// walk answers `engine_analysis_unavailable` inside `[server] readiness_timeout` instead
/// of holding the request past its deadline, and the next walk meets the same engine
/// process, which discards the held answer it reads first.
#[cfg(unix)]
// Traversal timeout failure: https://github.com/volarized/rift/issues/436
#[tokio::test]
async fn search_traversal_abandons_a_retry_in_flight_past_the_readiness_timeout() -> TestResult {
    let log = incoming_walks_past_the_readiness_timeout(HELD_RETRY_ENGINE, IMMEDIATE_RETRY).await?;
    assert!(
        log.lines().any(|line| line == "released"),
        "a walk after the first sends its retry to the held answer, and the engine answers it \
         once the walk has closed its document: {log}"
    );
    Ok(())
}

/// Runs three incoming walks under a 1 s `[server] readiness_timeout` over the `sh` engine
/// `script_source`, whose `[languages.rust.lsp]` table also holds `lsp_keys`, checks
/// the static caller, the engine timeout, and reuse of the same engine process, then
/// returns the log the engine appended to by the end of the third walk.
///
/// The engine's paused-clock unit owns the retry deadline. This integration covers the LSP
/// exchange and the live session after that retry is abandoned.
///
/// The first walk starts the engine, so whatever that start costs falls on it alone: the
/// walks after it spend their wait on a running engine. The second walk's closing
/// notification reaches the engine before the third walk's first request, so its lines
/// are in the returned log.
#[cfg(unix)]
async fn incoming_walks_past_the_readiness_timeout(
    script_source: &str,
    lsp_keys: &str,
) -> TestResult<String> {
    let engine = tempfile::tempdir()?;
    let script = engine.path().join("engine.sh");
    let log = engine.path().join("engine.log");
    std::fs::write(&script, script_source)?;
    let configuration = format!(
        "[server]\nreadiness_timeout = \"1s\"\n\n\
         [languages.rust.lsp]\ncommand = [\"sh\", \"{}\", \"{}\"]\n{lsp_keys}",
        script.display(),
        log.display()
    );
    let (_directory, client, _server_task) = served_workspace(
        &[
            ("Cargo.toml", RUST_LIBRARY),
            (
                "lib.rs",
                "pub fn beacon() {}\n\npub fn caller() {\n    beacon();\n}\n",
            ),
        ],
        Some(configuration),
    )
    .await?;
    call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &json!({"query": "beacon"})),
    )
    .await?;
    let started_lines = || {
        std::fs::read_to_string(&log).map_or(0, |text| {
            text.lines().filter(|line| *line == "start").count()
        })
    };
    let mut starts_after = Vec::new();
    for _walk in 0..3 {
        let (structured, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
            &client,
            tool_request(
                "search_retrieval",
                &json!({"traversal": {"seed": captured_seed(&client, "beacon", "lib.rs").await?}}),
            ),
        ))
        .await?;
        eprintln!("incoming walk: answer={structured}");
        assert_eq!(symbol_names(&structured), ["caller"], "{structured}");
        let warning = &warnings[0];
        assert_eq!(
            warning["code"],
            json!("engine_analysis_unavailable"),
            "{structured}"
        );
        assert!(
            warning["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("readiness_timeout")),
            "{structured}"
        );
        starts_after.push(started_lines());
    }
    let log = std::fs::read_to_string(&log)?;
    eprintln!("incoming: engine starts after each walk={starts_after:?} log={log:?}");
    assert_eq!(
        starts_after,
        [1, 1, 1],
        "every walk meets the one engine process"
    );

    client.cancel().await?;
    Ok(log)
}

/// A fake engine that registers one `**/*.rs` file watcher once initialized and appends
/// every `workspace/didChangeWatchedFiles` body it receives to the log named by `$1`. It
/// answers every request with an empty list.
const WATCHING_ENGINE: &str = r#"log="$1"
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}" ;;
    *'"method":"initialized"'*)
      frame '{"jsonrpc":"2.0","id":"watch","method":"client/registerCapability","params":{"registrations":[{"id":"watch-rust","method":"workspace/didChangeWatchedFiles","registerOptions":{"watchers":[{"globPattern":"**/*.rs"}]}}]}}' ;;
    *'"method":"workspace/didChangeWatchedFiles"'*)
      printf '%s\n' "$body" >> "$log" ;;
    *'"id":'[0-9]*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}" ;;
  esac
done
"#;

/// A publication's changed files reach the live engine session as one classified
/// `workspace/didChangeWatchedFiles` batch before the next walk asks it anything. The
/// edit touches files no walk opens: one modified, one created, one deleted.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_tells_the_engine_of_files_changed_outside_the_walk() -> TestResult {
    let engine = tempfile::tempdir()?;
    let script = engine.path().join("engine.sh");
    let notified = engine.path().join("notified.log");
    std::fs::write(&script, WATCHING_ENGINE)?;
    let configuration = format!(
        "[languages.rust.lsp]\ncommand = [\"sh\", \"{}\", \"{}\"]\n\
         retry = {{ attempts = 2, delay = \"1ms\", delay_limit = \"1ms\" }}\n",
        script.display(),
        notified.display()
    );
    let (directory, client, _server_task) = served_workspace(
        &[
            ("Cargo.toml", RUST_LIBRARY),
            (
                "lib.rs",
                "pub fn beacon() {}\n\npub fn caller() {\n    beacon();\n}\n",
            ),
            ("other.rs", "pub fn other_marker() {}\n"),
            ("gone.rs", "pub fn gone_marker() {}\n"),
        ],
        Some(configuration),
    )
    .await?;
    let seed = captured_seed(&client, "beacon", "lib.rs").await?;
    let walk = || {
        call_retrying_acceptance(
            &client,
            tool_request("search_retrieval", &json!({"traversal": {"seed": seed}})),
        )
    };
    walk().await?;
    assert!(!notified.exists(), "a new session is told nothing");

    std::fs::write(
        directory.path().join("other.rs"),
        "pub fn other_marker() {}\n\npub fn other_marker_two() {}\n",
    )?;
    std::fs::write(
        directory.path().join("added.rs"),
        "pub fn added_marker() {}\n",
    )?;
    std::fs::remove_file(directory.path().join("gone.rs"))?;
    let edited = std::time::Instant::now();
    for (name, present) in [
        ("other_marker_two", true),
        ("added_marker", true),
        ("gone_marker", false),
    ] {
        published_holds(&client, name, present, edited).await?;
    }
    let published = edited.elapsed();
    walk().await?;
    let fed = edited.elapsed();

    let text = std::fs::read_to_string(&notified)?;
    let mut changes: Vec<(String, u64)> = Vec::new();
    for line in text.lines() {
        let body: Value = serde_json::from_str(line)?;
        for change in body["params"]["changes"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            let uri = change["uri"].as_str().unwrap_or_default();
            let name = uri.rsplit('/').next().unwrap_or_default().to_owned();
            changes.push((name, change["type"].as_u64().unwrap_or_default()));
        }
    }
    eprintln!(
        "feed: published after {published:?}, walk answered after {fed:?}, \
         batches={} changes={changes:?}",
        text.lines().count()
    );
    changes.sort();
    assert_eq!(
        changes,
        vec![
            ("added.rs".to_owned(), 1),
            ("gone.rs".to_owned(), 3),
            ("other.rs".to_owned(), 2),
        ],
        "created, deleted, and changed reach the engine once each: {text}"
    );

    client.cancel().await?;
    Ok(())
}

/// The rift-lsp live Rust fixture, served with rust-analyzer 1.98 through rustup.
const LIVE_RUST_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        include_str!("../../rift-lsp/tests/fixtures/rust/Cargo.toml"),
    ),
    (
        "lib.rs",
        include_str!("../../rift-lsp/tests/fixtures/rust/lib.rs"),
    ),
    (
        "hub.rs",
        include_str!("../../rift-lsp/tests/fixtures/rust/hub.rs"),
    ),
    (
        "walk.rs",
        include_str!("../../rift-lsp/tests/fixtures/rust/walk.rs"),
    ),
    (
        "caller.rs",
        include_str!("../../rift-lsp/tests/fixtures/rust/caller.rs"),
    ),
];

const LIVE_RUST_ENGINE: &str =
    "[languages.rust.lsp]\ncommand = [\"rustup\", \"run\", \"1.98\", \"rust-analyzer\"]\n";

/// The kinds a live incoming walk follows: the references the language server resolves.
/// Static analysis captures the fixture's calls, imports, and containment too, and a walk
/// over every kind reaches a caller through the first edge the index holds, so only this
/// kind proves the language server answered.
const LIVE_INCOMING_KINDS: &[&str] = &["references"];

/// Walks from `seed` in `direction` under `kinds` until the reached names equal
/// `expected`, at most [`LIVE_WALK_ATTEMPTS_MAX`] times, printing each answer with its wall
/// time. Returns the attempt that matched, its answer, and its logged warnings.
async fn live_walk(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    label: &str,
    seed: &str,
    direction: &str,
    kinds: &[&str],
    expected: &[&str],
) -> TestResult<(usize, Value, Vec<Value>)> {
    let mut diagnostics = ReadDiagnostics::capture()?;
    for attempt in 1..=LIVE_WALK_ATTEMPTS_MAX {
        let started = std::time::Instant::now();
        let structured = call_retrying_acceptance(
            client,
            tool_request(
                "search_retrieval",
                &json!({
                    "traversal": {"seed": seed, "direction": direction, "kinds": kinds},
                    "include": {"providers": true},
                }),
            ),
        )
        .await?;
        assert!(structured.get("warnings").is_none(), "{structured}");
        let warnings = diagnostics.take()?;
        let reached = symbol_names(&structured);
        eprintln!(
            "live {label} attempt {attempt}: elapsed={:?} reached={reached:?} warnings={warnings:?}",
            started.elapsed()
        );
        if reached == expected {
            return Ok((attempt, structured, warnings));
        }
    }
    Err(format!("{label} never answered {expected:?}").into())
}

/// Incoming neighbors retain one caller-to-target edge, followed against its direction,
/// and return that edge.
fn direct_incoming(hit: &Value, seed: &str) -> TestResult<Value> {
    assert_eq!(hit["distance"], json!(1), "{hit}");
    let path = hit["traversal_path"]
        .as_array()
        .ok_or("an incoming neighbor carries its path")?;
    assert_eq!(path.len(), 1, "{hit}");
    let hop = &path[0];
    assert_eq!(hop["direction"], "in", "{hit}");
    assert_eq!(
        hop["edge"]["from"], hit["hit"]["symbol"]["fqdn"],
        "the reached declaration holds the reference: {hit}"
    );
    assert_eq!(hop["edge"]["to"], seed, "{hit}");
    Ok(hop["edge"].clone())
}

/// Whether a merged edge, read with the retrieval projection, names `provider` among its
/// producers (D29: the singular `provider` field left the wire).
fn provided_by(edge: &Value, provider: &str) -> bool {
    edge["providers"]
        .as_array()
        .is_some_and(|providers| providers.iter().any(|name| name == provider))
}

/// Each incoming neighbor is a reference the language server resolved.
fn assert_direct_incoming(answer: &Value, seed: &str) -> TestResult {
    for hit in results(answer) {
        let edge = direct_incoming(&hit, seed)?;
        assert_eq!(edge["kinds"], json!(["references"]), "{hit}");
        assert!(provided_by(&edge, "lsp"), "{hit}");
        eprintln!("live incoming edge: {edge}");
    }
    Ok(())
}

/// A walk over every kind reaches exactly `expected`, each neighbor through the static edge
/// of the paired kind the index holds for it. Returns the answer.
async fn assert_static_incoming(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    seed: &str,
    expected: &[(&str, &str)],
) -> TestResult<Value> {
    let answer = call_retrying_acceptance(
        client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": {"seed": seed, "direction": "in"},
                "include": {"providers": true},
            }),
        ),
    )
    .await?;
    let mut reached = Vec::new();
    for hit in results(&answer) {
        let edge = direct_incoming(&hit, seed)?;
        assert!(provided_by(&edge, "static"), "{hit}");
        let name = hit["hit"]["symbol"]["name"].as_str().unwrap_or_default();
        let kind = edge["kind"].as_str().unwrap_or_default();
        assert_eq!(edge["kinds"], json!([kind]), "{hit}");
        reached.push((name.to_owned(), kind.to_owned()));
    }
    reached.sort();
    let expected: Vec<(String, String)> = expected
        .iter()
        .map(|(name, kind)| ((*name).to_owned(), (*kind).to_owned()))
        .collect();
    assert_eq!(reached, expected, "{answer}");
    Ok(answer)
}

/// The static edges arriving at the Rust fixture's `beacon`: the module-scope imports in
/// caller.rs and walk.rs, the calls in `total` and `larger`, and `hub` containing it.
const RUST_STATIC_INCOMING: &[(&str, &str)] = &[
    ("caller", "imports"),
    ("hub", "contains"),
    ("larger", "calls"),
    ("total", "calls"),
    ("walk", "imports"),
];

/// The static calls arriving at the TypeScript fixture's `beacon`.
#[cfg(unix)]
const TYPESCRIPT_STATIC_INCOMING: &[(&str, &str)] =
    &[("Banner", "calls"), ("larger", "calls"), ("total", "calls")];

/// rust-analyzer answered the outgoing walk from `larger`: static analysis names `beacon`
/// too, but only the language server names `max` and `len`, which sit in the standard
/// library, so the walk drops them and counts them.
fn assert_standard_callees_dropped(warnings: &[Value]) -> TestResult {
    let dropped = warnings
        .iter()
        .find(|warning| warning["code"] == json!("callees_dropped"))
        .ok_or("the walk counts the callees it dropped")?;
    assert_eq!(
        dropped["callees"],
        json!(2),
        "`max` and `len` sit in the standard library: {warnings:?}"
    );
    Ok(())
}

/// Reads the established seed from the captured fixture before the first engine walk.
async fn live_seed(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &str,
    language: &str,
) -> TestResult<String> {
    let answer = call_retrying_acceptance(
        client,
        tool_request(
            "search_retrieval",
            &json!({"query": name, "target": "symbol", "include": {"source": true}, "max_results": 1000}),
        ),
    )
    .await?;
    let hits = answer["results"].as_array().ok_or("captured symbol hits")?;
    let mut exact = hits.iter().filter(|hit| {
        hit["hit"]["symbol"]["name"] == name && hit["hit"]["symbol"]["language"] == language
    });
    let hit = exact.next().ok_or("captured seed declaration")?;
    assert!(exact.next().is_none(), "one exact fixture seed: {answer}");
    let identity = hit["hit"]["symbol"]["fqdn"]
        .as_str()
        .ok_or("captured seed has an established identity")?;
    let parsed = rift_protocol::identity::SymbolFqdn::parse(identity)?;
    assert_eq!(
        parsed.namespace(),
        rift_protocol::identity::SymbolNamespace::Local,
        "fixture owner: {answer}"
    );
    assert_eq!(parsed.as_str(), identity);
    Ok(identity.to_owned())
}

/// Walks one live answer may take while rust-analyzer loads the fixture.
const LIVE_WALK_ATTEMPTS_MAX: usize = 10;

/// The first walk on a cold rust-analyzer answers the callee on its first request, since
/// the walk waits out the load instead of taking the empty prepare rust-analyzer answers
/// while loading. rust-analyzer runs in client watcher mode, so it learns of a file no read
/// opens only through the server's feed. `beacon` becomes `beacon2` in hub.rs, below a
/// new `helper`, and caller.rs gains `again`. The outgoing walk from `larger` opens only
/// walk.rs, and the incoming read of `beacon2` opens only hub.rs.
/// Incoming walks read rust-analyzer's references alone: the calls in `total` and
/// `larger`, and in `again` after the edit. A walk over every kind reaches the static edges
/// instead, before the edit and after it: those calls, the module-scope imports in `caller`
/// and `walk`, and `hub` containing the seed.
#[tokio::test]
async fn live_rust_analyzer_walks_answer_a_rename_in_an_unopened_file() -> TestResult {
    if !live_engine_gate::engine_live() {
        return Ok(());
    }
    let started = std::time::Instant::now();
    let (directory, client, _server_task) =
        served_workspace(LIVE_RUST_FILES, Some(LIVE_RUST_ENGINE.to_owned())).await?;
    call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &json!({"query": "beacon"})),
    )
    .await?;
    let larger = live_seed(&client, "larger", "rust").await?;
    let beacon = live_seed(&client, "beacon", "rust").await?;
    let (cold, _answer, warnings) =
        live_walk(&client, "outgoing before", &larger, "out", &[], &["beacon"]).await?;
    assert_eq!(
        cold, 1,
        "the first walk waits out rust-analyzer's load instead of taking the empty prepare \
         it answers while loading as final"
    );
    assert_standard_callees_dropped(&warnings)?;
    let (_, incoming, _warnings) = live_walk(
        &client,
        "incoming before",
        &beacon,
        "in",
        LIVE_INCOMING_KINDS,
        &["larger", "total"],
    )
    .await?;
    assert_direct_incoming(&incoming, &beacon)?;
    assert_static_incoming(&client, &beacon, RUST_STATIC_INCOMING).await?;
    eprintln!("live: warm after {:?}", started.elapsed());

    std::fs::write(
        directory.path().join("hub.rs"),
        "pub fn helper() -> i32 {\n    0\n}\n\npub fn beacon2(value: i32) -> i32 {\n    value\n}\n",
    )?;
    std::fs::write(
        directory.path().join("walk.rs"),
        include_str!("../../rift-lsp/tests/fixtures/rust/walk.rs").replace("beacon", "beacon2"),
    )?;
    std::fs::write(
        directory.path().join("caller.rs"),
        "use crate::hub::beacon2;\n\npub fn total() -> i32 {\n    beacon2(2)\n}\n\n\
         pub fn again() -> i32 {\n    beacon2(3)\n}\n",
    )?;
    let edited = std::time::Instant::now();
    for (name, present) in [("beacon2", true), ("again", true), ("beacon", false)] {
        published_holds(&client, name, present, edited).await?;
    }
    eprintln!("live: published after {:?}", edited.elapsed());
    let (outgoing, _answer, warnings) =
        live_walk(&client, "outgoing after", &larger, "out", &[], &["beacon2"]).await?;
    assert_standard_callees_dropped(&warnings)?;
    eprintln!("live: outgoing fresh after {:?}", edited.elapsed());
    let beacon2 = live_seed(&client, "beacon2", "rust").await?;
    let (incoming, answer, _warnings) = live_walk(
        &client,
        "incoming after",
        &beacon2,
        "in",
        LIVE_INCOMING_KINDS,
        &["again", "larger", "total"],
    )
    .await?;
    assert_direct_incoming(&answer, &beacon2)?;
    let mut fresh = vec![("again", "calls")];
    fresh.extend_from_slice(RUST_STATIC_INCOMING);
    assert_static_incoming(&client, &beacon2, &fresh).await?;
    eprintln!("live: incoming fresh after {:?}", edited.elapsed());
    assert_eq!(
        (outgoing, incoming),
        (1, 1),
        "both answer the edit on the first walk"
    );

    client.cancel().await?;
    Ok(())
}

/// The rift-lsp live TypeScript fixture: `larger` in walk.ts calls `beacon` from hub.ts and
/// `Math.max` from TypeScript's own lib, and `total` and the TSX `Banner` call `beacon` too.
#[cfg(unix)]
const LIVE_TYPESCRIPT_FILES: &[(&str, &str)] = &[
    (
        "tsconfig.json",
        include_str!("../../rift-lsp/tests/fixtures/typescript/tsconfig.json"),
    ),
    (
        "hub.ts",
        include_str!("../../rift-lsp/tests/fixtures/typescript/hub.ts"),
    ),
    (
        "caller.ts",
        include_str!("../../rift-lsp/tests/fixtures/typescript/caller.ts"),
    ),
    (
        "view.tsx",
        include_str!("../../rift-lsp/tests/fixtures/typescript/view.tsx"),
    ),
    (
        "walk.ts",
        include_str!("../../rift-lsp/tests/fixtures/typescript/walk.ts"),
    ),
];

/// The typescript-language-server the fixture's lockfile pins, run from the workspace's
/// own `node_modules` for both dialects, with that folder left out of the index.
#[cfg(unix)]
fn live_typescript_engine() -> String {
    format!(
        "[source]\nexclude = [\"node_modules/**\"]\n\n\
         [languages.typescript]\nlsp = \"typescript\"\n\n\
         [languages.\"typescript:tsx\"]\nlsp = \"typescript\"\n\n\
         [lsp.typescript]\ncommand = [\"{}\", \"--stdio\"]\n\n\
         [lsp.typescript.initialization_options.tsserver]\nuseSyntaxServer = \"never\"\n",
        typescript_install::LANGUAGE_SERVER_PROGRAM
    )
}

#[cfg(unix)]
fn install_captured_typescript_engine(root: &std::path::Path) {
    typescript_install::install_typescript_engine(root);
    let path = root.join("package.json");
    let mut metadata: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("installed package metadata"))
            .expect("captured package metadata");
    metadata["version"] = json!("1.0.0");
    metadata["exports"] = json!({
        "./hub": "./hub.ts",
        "./walk": "./walk.ts",
        "./caller": "./caller.ts",
        "./view": "./view.tsx"
    });
    std::fs::write(
        path,
        serde_json::to_vec(&metadata).expect("package metadata bytes"),
    )
    .expect("captured package entry points");
}

/// typescript-language-server answers both walk directions through `search`, each on its
/// first walk, since the walk waits out the project load. The outgoing walk from `larger`
/// reaches `beacon`, and addresses `Math.max` in the `typescript` package the workspace
/// installs, whose lib declares it: with the global API off it drops, and the answer names
/// why. The incoming walk to `beacon` reads the language server's references alone and
/// reaches `larger`, `total`, and the TSX `Banner`; a walk over every kind reaches them
/// through the calls static analysis captured.
#[cfg(unix)]
#[tokio::test]
async fn live_typescript_language_server_walks_both_directions() -> TestResult {
    if !live_engine_gate::engine_live() {
        return Ok(());
    }
    let started = std::time::Instant::now();
    let mut files = typescript_install::typescript_package_files().to_vec();
    files.extend_from_slice(LIVE_TYPESCRIPT_FILES);
    let (_directory, client, _server_task) = workspace_client::served_prepared_workspace(
        &files,
        Some(live_typescript_engine()),
        install_captured_typescript_engine,
    )
    .await?;
    call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &json!({"query": "beacon"})),
    )
    .await?;
    let larger = live_seed(&client, "larger", "typescript").await?;
    let beacon = live_seed(&client, "beacon", "typescript").await?;
    let (outgoing, answer, warnings) = live_walk(
        &client,
        "typescript outgoing",
        &larger,
        "out",
        &[],
        &["beacon"],
    )
    .await?;
    eprintln!("live typescript: outgoing after {:?}", started.elapsed());
    let hop = &results(&answer)[0]["traversal_path"][0];
    assert_eq!(hop["direction"], json!("out"), "{answer}");
    assert_eq!(hop["edge"]["kinds"], json!(["calls"]), "{answer}");
    assert_eq!(warnings.len(), 2, "{answer}");
    assert_eq!(warnings[0]["code"], json!("callees_dropped"), "{answer}");
    assert_eq!(
        warnings[0]["callees"],
        json!(1),
        "`Math.max` sits in TypeScript's own lib: {answer}"
    );
    assert_eq!(
        warnings[1],
        json!({"code": "global_access_disabled"}),
        "the lib is a package file the global API names: {answer}"
    );
    let (incoming, answer, warnings) = live_walk(
        &client,
        "typescript incoming",
        &beacon,
        "in",
        LIVE_INCOMING_KINDS,
        &["Banner", "larger", "total"],
    )
    .await?;
    eprintln!("live typescript: incoming after {:?}", started.elapsed());
    assert_direct_incoming(&answer, &beacon)?;
    assert!(warnings.is_empty(), "{answer}");
    assert_static_incoming(&client, &beacon, TYPESCRIPT_STATIC_INCOMING).await?;
    assert_eq!(
        (outgoing, incoming),
        (1, 1),
        "both walks answer on the first request"
    );

    client.cancel().await?;
    Ok(())
}

/// With no language engine configured, static analysis alone answers an incoming walk over
/// every kind: the imports, calls, and containment the Rust fixture holds for `beacon`.
#[tokio::test]
async fn search_traversal_incoming_reaches_every_static_rust_edge_kind() -> TestResult {
    let (_directory, client, _server_task) = served_workspace(LIVE_RUST_FILES, None).await?;
    let beacon = captured_seed(&client, "beacon", "hub.rs").await?;
    let (answer, warnings) = ReadDiagnostics::observe(assert_static_incoming(
        &client,
        &beacon,
        RUST_STATIC_INCOMING,
    ))
    .await?;
    assert!(warnings.is_empty(), "{answer}");
    client.cancel().await?;
    Ok(())
}

/// With no language engine configured, static analysis alone answers an incoming walk over
/// every kind: the calls to `beacon` in both TypeScript dialects.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_incoming_reaches_static_typescript_calls() -> TestResult {
    let mut files = typescript_install::typescript_package_files().to_vec();
    files.extend_from_slice(LIVE_TYPESCRIPT_FILES);
    let (_directory, client, _server_task) = served_workspace(&files, None).await?;
    let beacon = captured_seed(&client, "beacon", "hub.ts").await?;
    let (answer, warnings) = ReadDiagnostics::observe(assert_static_incoming(
        &client,
        &beacon,
        TYPESCRIPT_STATIC_INCOMING,
    ))
    .await?;
    assert!(warnings.is_empty(), "{answer}");
    client.cancel().await?;
    Ok(())
}

/// Waits until the current publication holds `name` as a symbol, or no longer does,
/// searching again [`PUBLICATION_POLL`] after each answer until [`PUBLICATION_WAIT`] has
/// passed since `edited`, the instant the files were written.
///
/// The wait is bounded by elapsed time, not by a count of searches: a search takes longer
/// on a slower runner, and a count of them could outlast the harness's deadline before
/// this message prints.
async fn published_holds(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &str,
    present: bool,
    edited: std::time::Instant,
) -> TestResult {
    let mut searches = 0_u32;
    loop {
        let structured = call_retrying_acceptance(
            client,
            tool_request("search_retrieval", &json!({"query": name})),
        )
        .await?;
        searches += 1;
        if symbol_names(&structured).iter().any(|held| held == name) == present {
            return Ok(());
        }
        if edited.elapsed() >= PUBLICATION_WAIT {
            return Err(format!(
                "the publication did not settle on {name} present={present} within \
                 {PUBLICATION_WAIT:?} of the edit, after {searches} searches"
            )
            .into());
        }
        tokio::time::sleep(PUBLICATION_POLL).await;
    }
}

/// How long an edit's publication may take to become current, from the edit: a fifth of
/// nextest's 60 s deadline, so a publication that never lands fails with its own message.
const PUBLICATION_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The pause between two searches while [`published_holds`] waits.
const PUBLICATION_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// The embedded `ty` engine under the default retry table and `settle_delay`: it declares
/// itself ready at its start, so a walk takes its first answer.
const OUTGOING_ENGINE: &str = "[languages.python.lsp]\nembedded = \"ty\"\n";

/// [`CALL_GRAPH_FILES`] plus a module that calls into the standard library and holds a
/// class whose body makes a call.
const OUTGOING_FILES: &[(&str, &str)] = &[
    ("pyproject.toml", OUTGOING_METADATA),
    CALL_GRAPH_FILES[1],
    (
        "extra.py",
        "from graph import leaf\n\nLIMIT = 3\n\n\
         def counted() -> int:\n    return len([leaf()]) + LIMIT\n\n\
         class Holder:\n    size = counted()\n\n    def grow(self) -> int:\n        return root_call()\n\n\
         def root_call() -> int:\n    return 1\n",
    ),
];

#[tokio::test]
async fn search_traversal_outgoing_depth_one_reaches_the_direct_callees() -> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(OUTGOING_ENGINE.to_owned())).await?;

    let started = std::time::Instant::now();
    let (structured, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({ "traversal": { "seed": captured_seed(&client, "root", "graph.py").await?, "direction": "out" } }),
        ),
    )).await?;
    eprintln!("outgoing depth 1: {:?}", started.elapsed());

    assert_eq!(
        symbol_names(&structured),
        ["branch_a", "branch_b"],
        "{structured}"
    );
    for hit in results(&structured) {
        assert_eq!(hit["distance"], json!(1), "{hit}");
        let hop = &hit["traversal_path"][0];
        assert_eq!(hop["direction"], json!("out"), "{hit}");
        assert_eq!(
            hop["edge"]["from"],
            json!(captured_seed(&client, "root", "graph.py").await?),
            "{hit}"
        );
        assert_eq!(hop["edge"]["kinds"], json!(["calls"]), "{hit}");
    }
    assert!(warnings.is_empty(), "{structured}");

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn search_traversal_outgoing_depth_two_reaches_the_callees_of_the_callees() -> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(OUTGOING_ENGINE.to_owned())).await?;

    let started = std::time::Instant::now();
    let structured = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({ "traversal": { "seed": captured_seed(&client, "root", "graph.py").await?, "direction": "out", "depth": 2 } }),
        ),
    )
    .await?;
    eprintln!("outgoing depth 2: {:?}", started.elapsed());

    assert_eq!(
        symbol_names(&structured),
        ["branch_a", "branch_b", "leaf"],
        "{structured}"
    );
    let leaf = results(&structured)
        .into_iter()
        .find(|hit| hit["hit"]["symbol"]["name"] == json!("leaf"))
        .ok_or("leaf must be a hit")?;
    assert_eq!(leaf["distance"], json!(2), "{leaf}");
    assert_eq!(
        leaf["traversal_path"][1]["edge"]["to"],
        json!(captured_seed(&client, "leaf", "graph.py").await?),
        "{leaf}"
    );

    let only_leaf = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": { "seed": captured_seed(&client, "root", "graph.py").await?, "direction": "out", "depth": 2, "to": captured_seed(&client, "leaf", "graph.py").await? }
            }),
        ),
    )
    .await?;
    assert_eq!(symbol_names(&only_leaf), ["leaf"], "{only_leaf}");

    client.cancel().await?;
    Ok(())
}

/// `query` and an outgoing walk merge as an incoming walk does, and kinds filter on
/// `calls`: `references` has no outgoing lane, so asking for it alone refuses and beside
/// `calls` it warns.
#[tokio::test]
async fn search_traversal_outgoing_merges_with_query_and_filters_on_calls() -> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(CALL_GRAPH_FILES, Some(OUTGOING_ENGINE.to_owned())).await?;

    let (merged, merged_warnings) = populated_answer(
        &client,
        "search_retrieval",
        &json!({
            "query": "branch_a",
            "target": "symbol",
            "traversal": { "seed": captured_seed(&client, "root", "graph.py").await?, "direction": "out", "kinds": ["calls"] }
        }),
    )
    .await?;
    let hit = results(&merged)
        .into_iter()
        .find(|hit| hit["hit"]["symbol"]["name"] == json!("branch_a"))
        .ok_or("branch_a must be a hit")?;
    let matched_by = hit["matched_by"].as_array().ok_or("matched_by")?;
    assert!(matched_by.contains(&json!("name")), "{hit}");
    assert!(matched_by.contains(&json!("edge")), "{hit}");
    assert!(merged_warnings.is_empty(), "{merged}");

    let (warned, warned_warnings) = populated_answer(
        &client,
        "search_retrieval",
        &json!({
            "traversal": {
                "seed": captured_seed(&client, "root", "graph.py").await?, "direction": "out", "kinds": ["references", "calls"]
            }
        }),
    )
    .await?;
    assert_eq!(symbol_names(&warned), ["branch_a", "branch_b"], "{warned}");
    assert_eq!(warned_warnings[0]["code"], json!("edge_coverage_missing"));
    assert_eq!(warned_warnings[0]["kinds"], json!(["references"]));

    let code = refusal_code(
        &client,
        &json!({"traversal": {"seed": captured_seed(&client, "root", "graph.py").await?, "direction": "out", "kinds": ["references"]}}),
    )
    .await?;
    assert_eq!(code, ErrorCode::CapabilityUnavailable);

    client.cancel().await?;
    Ok(())
}

/// With `[global] enabled = false`, a standard library callee (`len`, answered in ty's
/// vendored `builtins.pyi`) is named by no declaration, so its edge drops, the answer counts
/// it in `callees_dropped` beside the warning naming the global API off, and the project
/// callee stays; a class seed answers the calls in its own body alone (`counted`, not
/// `root_call` inside `grow`).
#[tokio::test]
async fn search_traversal_outgoing_drops_a_standard_library_callee_and_walks_a_class_body()
-> TestResult {
    let (_directory, client, _server_task) =
        served_workspace(OUTGOING_FILES, Some(OUTGOING_ENGINE.to_owned())).await?;

    let (counted, counted_warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": {
                    "seed": captured_seed(&client, "counted", "extra.py").await?, "direction": "out"
                }
            }),
        ),
    ))
    .await?;
    assert_eq!(symbol_names(&counted), ["LIMIT", "leaf"], "{counted}");

    let warnings = counted_warnings;
    assert_eq!(warnings.len(), 2, "{counted}");
    assert_eq!(warnings[0]["code"], json!("callees_dropped"), "{counted}");
    assert_eq!(warnings[0]["callees"], json!(1), "{counted}");
    assert_eq!(
        warnings[1],
        json!({"code": "global_access_disabled"}),
        "{counted}"
    );

    let (holder, holder_warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": {
                    "seed": captured_seed(&client, "Holder", "extra.py").await?, "direction": "out", "kinds": ["calls"]
                }
            }),
        ),
    )).await?;
    assert_eq!(symbol_names(&holder), ["counted"], "{holder}");
    assert!(
        holder_warnings.is_empty(),
        "every callee the class body names is in the project: {holder}"
    );

    client.cancel().await?;
    Ok(())
}

/// Once the engine reads ready, an empty prepare at the seed refuses, naming the seed's
/// kind; the incoming walk's other refusals stay: a walk beside `change` refuses.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_outgoing_from_a_seed_without_a_call_hierarchy_item_refuses() -> TestResult
{
    let (_engine, configuration) = fake_engine::rust_engine(fake_engine::READY_UNPREPARED_ENGINE)?;
    let (_directory, client, _server_task) = served_workspace(
        &[
            ("Cargo.toml", RUST_LIBRARY),
            ("lib.rs", "pub struct Beacon;\n\npub fn caller() {}\n"),
        ],
        Some(configuration),
    )
    .await?;
    call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &json!({"query": "Beacon"})),
    )
    .await?;

    let failure = failed_call(
        client
            .call_tool(tool_request(
                "search_retrieval",
                &json!({
                    "traversal": { "seed": captured_seed(&client, "Beacon", "lib.rs").await?, "direction": "out" }
                }),
            ))
            .await,
    )?;
    assert_eq!(
        failure.code,
        ErrorCode::CapabilityUnavailable,
        "{failure:?}"
    );
    assert!(failure.message.contains("of kind `struct`"), "{failure:?}");

    let code = refusal_code(
        &client,
        &json!({
            "change": {"from": {"revision": "baseline"}},
            "traversal": {"seed": captured_seed(&client, "caller", "lib.rs").await?, "direction": "out"}
        }),
    )
    .await?;
    assert_eq!(code, ErrorCode::CapabilityUnavailable);

    client.cancel().await?;
    Ok(())
}

/// The `PROGRESS` step of an engine that begins and ends its work at start, so the session
/// reads it ready once quiet.
#[cfg(unix)]
const ANNOUNCED_WORK: &str = announced_work::ANNOUNCED_WORK;

/// A line past the end of `lib.rs`, which no served byte holds.
#[cfg(unix)]
const UNSERVED_LINES: fake_engine::ScriptedLines = fake_engine::ScriptedLines {
    callee: 50,
    caller: 50,
};

/// An engine that announces no work reads unconfirmed, so a walk in either direction takes
/// its answer once the session read it quiet past `settle_delay`, and the answer names the
/// engine in `engine_readiness_unconfirmed`.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_over_an_engine_that_announces_nothing_warns_readiness_unconfirmed()
-> TestResult {
    let (_engine, (_directory, client, _server_task)) = fake_engine::scripted_calls_workspace(
        fake_engine::UNANNOUNCED_WORK,
        fake_engine::SERVED_LINES,
    )
    .await?;
    for (seed, direction, reached) in [
        (
            captured_seed(&client, "caller", "lib.rs").await?,
            "out",
            "beacon",
        ),
        (
            captured_seed(&client, "beacon", "lib.rs").await?,
            "in",
            "caller",
        ),
    ] {
        let (structured, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
            &client,
            tool_request(
                "search_retrieval",
                &json!({"traversal": {"seed": seed, "direction": direction}}),
            ),
        ))
        .await?;
        assert_eq!(symbol_names(&structured), [reached], "{structured}");

        assert_eq!(warnings.len(), 1, "{structured}");
        assert_eq!(
            warnings[0]["code"],
            json!("engine_readiness_unconfirmed"),
            "{structured}"
        );
        assert_eq!(warnings[0]["processes"], json!(["rust"]), "{structured}");
    }

    client.cancel().await?;
    Ok(())
}

/// An engine answer outside the served `lib.rs` drops the engine contribution with
/// `engine_analysis_unavailable` in either direction and retains the static edge.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_over_an_unmappable_engine_answer_warns_in_both_directions() -> TestResult
{
    let (_engine, (_directory, client, _server_task)) =
        fake_engine::scripted_calls_workspace(ANNOUNCED_WORK, UNSERVED_LINES).await?;
    for (seed, direction) in [
        (captured_seed(&client, "caller", "lib.rs").await?, "out"),
        (captured_seed(&client, "beacon", "lib.rs").await?, "in"),
    ] {
        let (structured, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
            &client,
            tool_request(
                "search_retrieval",
                &json!({"traversal": {"seed": seed, "direction": direction}}),
            ),
        ))
        .await?;
        let expected = if direction == "out" {
            "beacon"
        } else {
            "caller"
        };
        assert_eq!(symbol_names(&structured), [expected], "{structured}");

        assert_eq!(warnings.len(), 1, "{structured}");
        assert_eq!(
            warnings[0]["code"],
            json!("engine_analysis_unavailable"),
            "{structured}"
        );
        assert_eq!(warnings[0]["language"], json!("rust"), "{structured}");
        let operation = if direction == "out" {
            "engine calls"
        } else {
            "engine references"
        };
        assert_eq!(
            warnings[0]["detail"],
            json!(format!(
                "the addressed content exists but its bytes cannot be served: operation {operation}, detail position line 50 is outside document line count 6"
            )),
            "the engine answer is outside the served document: {structured}"
        );
    }

    client.cancel().await?;
    Ok(())
}

/// A `sh` engine that reads analyzing on every attempt, as [`ANALYZING_ENGINE`] does, and
/// holds its answer to the first request after its first `didOpen` for 1.2 s: past a 1 s
/// `[server] readiness_timeout` for the walk that sent it, and over before the next walk
/// needs an answer. It appends `start` at each start, `open` and `close` per document
/// notification, and `late` when it reads the held request, to the file its first
/// argument names.
#[cfg(unix)]
const LATE_FIRST_ANSWER_ENGINE: &str = r#"echo start >> "$1"
opens=0
asked=0
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}' ;;
    *'"method":"textDocument/didOpen"'*)
      opens=$((opens + 1))
      echo open >> "$1" ;;
    *'"method":"textDocument/didClose"'*)
      echo close >> "$1" ;;
    *'"id":'*)
      asked=$((asked + 1))
      if [ "$opens" -eq 1 ] && [ "$asked" -eq 1 ]; then
        echo late >> "$1"
        sleep 1.2
      fi
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}" ;;
  esac
done
"#;

/// Longest wait for a fake engine to read what the server already wrote to it.
#[cfg(unix)]
const ENGINE_LOG_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// Interval between two reads of a fake engine's log.
#[cfg(unix)]
const ENGINE_LOG_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Waits until the engine's log holds `lines` lines, or [`ENGINE_LOG_WAIT`] passes and the
/// caller's own assertion reports what it holds.
///
/// A walk ends at its deadline whether or not its engine has read the frames the walk wrote,
/// so a log read right after the walk can miss lines the engine has yet to append.
#[cfg(unix)]
async fn engine_log_reaches(log: &std::path::Path, lines: usize) {
    let deadline = tokio::time::Instant::now() + ENGINE_LOG_WAIT;
    while std::fs::read_to_string(log).map_or(0, |text| text.lines().count()) < lines
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(ENGINE_LOG_POLL).await;
    }
}

/// A walk whose engine answers only after the request deadline ends its wait at the walk's
/// deadline: the session cancels the request, the walk answers its static edge with
/// `engine_analysis_unavailable`, and it keeps its engine session. The next walk is served
/// by the same engine process, which reads `didClose` for the document the first walk opened
/// before it reads that document's next `didOpen`, and the first walk's late answer is
/// discarded on the way.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_refused_at_the_request_deadline_keeps_the_engine() -> TestResult {
    let engine = tempfile::tempdir()?;
    let script = engine.path().join("engine.sh");
    let log = engine.path().join("engine.log");
    std::fs::write(&script, LATE_FIRST_ANSWER_ENGINE)?;
    let configuration = format!(
        "[server]\nreadiness_timeout = \"1s\"\n\n\
         [languages.rust.lsp]\ncommand = [\"sh\", \"{}\", \"{}\"]\n",
        script.display(),
        log.display()
    );
    let (_directory, client, _server_task) = served_workspace(
        &[
            ("Cargo.toml", RUST_LIBRARY),
            (
                "lib.rs",
                "pub fn beacon() {}\n\npub fn caller() {\n    beacon();\n}\n",
            ),
        ],
        Some(configuration),
    )
    .await?;
    call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &json!({"query": "beacon"})),
    )
    .await?;
    let walk = tool_request(
        "search_retrieval",
        &json!({"traversal": {"seed": captured_seed(&client, "beacon", "lib.rs").await?}}),
    );

    let mut diagnostics = ReadDiagnostics::capture()?;
    let first = client.call_tool(walk.clone()).await?;
    assert_ne!(first.is_error, Some(true), "{first:?}");
    let first = first
        .structured_content
        .ok_or("the cut walk answers with structured content")?;
    assert!(first.get("warnings").is_none(), "{first}");
    let first_warnings = diagnostics.take()?;
    assert_eq!(symbol_names(&first), ["caller"], "{first}");
    assert_eq!(
        first_warnings[0]["code"],
        json!("engine_analysis_unavailable"),
        "{first}"
    );

    let (structured, warnings) =
        ReadDiagnostics::observe(call_retrying_acceptance(&client, walk)).await?;
    assert_eq!(
        warnings[0]["code"],
        json!("engine_analysis_unavailable"),
        "{structured}"
    );
    engine_log_reaches(&log, 5).await;
    client.cancel().await?;
    let recorded = std::fs::read_to_string(&log)?;
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(
        lines.iter().filter(|line| **line == "start").count(),
        1,
        "both walks meet the one engine process: {lines:?}"
    );
    assert_eq!(
        lines.get(1..5),
        Some(&["open", "late", "close", "open"][..]),
        "the next walk closes the refused walk's document before it opens it again"
    );
    Ok(())
}

/// A `sh` engine serving call hierarchy over `lib.rs` that announces work at start and holds
/// it until the file its second argument names exists: until then it answers no call
/// hierarchy request, so each one waits past `[languages.rust.lsp] request_timeout`. The
/// first call hierarchy request it reads once that file exists ends the work, and every
/// request from then on is answered at once: `caller` is prepared at any position and calls
/// `beacon`. Each start appends `start` to the file its first argument names.
#[cfg(unix)]
const LOADING_ENGINE: &str = r#"echo start >> "$1"
loading=1
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in *'"uri":"'*) uri=${body#*\"uri\":\"}; uri=${uri%%\"*} ;; *) uri= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true,\"callHierarchyProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}' ;;
    *'"method":"$/cancelRequest"'*) ;;
    *'"method":"textDocument/prepareCallHierarchy"'*)
      if [ "$loading" -eq 1 ] && [ ! -e "$2" ]; then
        :
      else
        if [ "$loading" -eq 1 ]; then
          loading=0
          frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"end"}}}'
        fi
        frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"name\":\"caller\",\"kind\":12,\"uri\":\"$uri\",\"range\":{\"start\":{\"line\":2,\"character\":0},\"end\":{\"line\":4,\"character\":1}},\"selectionRange\":{\"start\":{\"line\":2,\"character\":7},\"end\":{\"line\":2,\"character\":13}}}]}"
      fi ;;
    *'"method":"callHierarchy/outgoingCalls"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"to\":{\"name\":\"beacon\",\"kind\":12,\"uri\":\"$uri\",\"range\":{\"start\":{\"line\":0,\"character\":0},\"end\":{\"line\":0,\"character\":18}},\"selectionRange\":{\"start\":{\"line\":0,\"character\":7},\"end\":{\"line\":0,\"character\":13}}},\"fromRanges\":[]}]}" ;;
    *'"method":"exit"'*)
      exit 0 ;;
    *'"id":'[0-9]*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}" ;;
  esac
done
"#;

/// A walk whose request waits past `request_timeout` on an engine that announced work keeps
/// that engine: the walk made while the engine holds its work carries
/// `engine_analysis_unavailable`, a walk after the engine ends that work takes its answer,
/// and one engine process serves every walk.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_waiting_on_announced_work_keeps_the_engine() -> TestResult {
    let engine = tempfile::tempdir()?;
    let script = engine.path().join("engine.sh");
    let log = engine.path().join("engine.log");
    let loaded = engine.path().join("loaded");
    std::fs::write(&script, LOADING_ENGINE)?;
    let configuration = format!(
        "[server]\nreadiness_timeout = \"1500ms\"\n\n\
         [languages.rust.lsp]\ncommand = [\"sh\", \"{}\", \"{}\", \"{}\"]\n\
         request_timeout = \"1s\"\n",
        script.display(),
        log.display(),
        loaded.display()
    );
    let (_directory, client, _server_task) = served_workspace(
        &[
            ("Cargo.toml", RUST_LIBRARY),
            (
                "lib.rs",
                "pub fn beacon() {}\n\npub fn caller() {\n    beacon();\n}\n",
            ),
        ],
        Some(configuration),
    )
    .await?;
    call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &json!({"query": "caller"})),
    )
    .await?;
    let walk = tool_request(
        "search_retrieval",
        &json!({"traversal": {"seed": captured_seed(&client, "caller", "lib.rs").await?, "direction": "out"}}),
    );
    let (first, first_warnings) =
        ReadDiagnostics::observe(call_retrying_acceptance(&client, walk.clone())).await?;
    let codes: Vec<&Value> = first_warnings
        .iter()
        .map(|warning| &warning["code"])
        .collect();
    assert_eq!(
        codes,
        [&json!("engine_analysis_unavailable")],
        "the walk made while the engine holds its work: warnings {first_warnings:?}, answer {first}"
    );
    std::fs::write(&loaded, "")?;
    let mut answered = None;
    for _walk in 0..20 {
        let (structured, warnings) =
            ReadDiagnostics::observe(call_retrying_acceptance(&client, walk.clone())).await?;
        if warnings.is_empty() {
            answered = Some(structured);
            break;
        }
    }
    let answered = answered.ok_or("a later walk takes the engine's answer")?;
    assert_eq!(symbol_names(&answered), ["beacon"], "{answered}");
    client.cancel().await?;
    let recorded = std::fs::read_to_string(&log)?;
    assert_eq!(
        recorded.lines().filter(|line| *line == "start").count(),
        1,
        "every walk meets the one engine process: {recorded}"
    );
    Ok(())
}

/// A `sh` engine that takes 1.2 s to start, past a 1 s `[server] readiness_timeout`, and
/// then reads analyzing on every attempt, as [`ANALYZING_ENGINE`] does. Each start appends
/// `start` to the file its first argument names.
#[cfg(unix)]
const SLOW_START_ENGINE: &str = r#"echo start >> "$1"
sleep 1.2
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}' ;;
    *'"id":'*) frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}" ;;
  esac
done
"#;

/// A walk whose engine is still starting when `[server] readiness_timeout` is spent is
/// refused with `temporarily_unavailable` and `retry: same_request`, and the start
/// keeps running: the next walk meets the one engine process that start brought up.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_refused_while_the_engine_starts_keeps_the_start() -> TestResult {
    let engine = tempfile::tempdir()?;
    let script = engine.path().join("engine.sh");
    let log = engine.path().join("engine.log");
    std::fs::write(&script, SLOW_START_ENGINE)?;
    let configuration = format!(
        "[server]\nreadiness_timeout = \"1s\"\n\n\
         [languages.rust.lsp]\ncommand = [\"sh\", \"{}\", \"{}\"]\n",
        script.display(),
        log.display()
    );
    let (_directory, client, _server_task) = served_workspace(
        &[
            ("Cargo.toml", RUST_LIBRARY),
            (
                "lib.rs",
                "pub fn beacon() {}\n\npub fn caller() {\n    beacon();\n}\n",
            ),
        ],
        Some(configuration),
    )
    .await?;
    call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &json!({"query": "beacon"})),
    )
    .await?;
    let walk = tool_request(
        "search_retrieval",
        &json!({"traversal": {"seed": captured_seed(&client, "beacon", "lib.rs").await?}}),
    );

    // The second walk overlaps the engine startup the first walk began.
    // Keep one tracing dispatcher for that startup and both walks.
    let mut diagnostics = ReadDiagnostics::capture()?;
    let refused = failed_call(client.call_tool(walk.clone()).await)?;
    assert_eq!(
        refused.code,
        ErrorCode::TemporarilyUnavailable,
        "{refused:?}"
    );
    assert_eq!(refused.retry, RetryDirective::SameRequest, "{refused:?}");
    drop(diagnostics.take()?);

    let structured = call_retrying_acceptance(&client, walk).await?;
    assert!(structured.get("warnings").is_none(), "{structured}");
    let warnings = diagnostics.take()?;
    assert_eq!(
        warnings[0]["code"],
        json!("engine_analysis_unavailable"),
        "{structured}"
    );
    client.cancel().await?;
    let recorded = std::fs::read_to_string(&log)?;
    assert_eq!(
        recorded.lines().filter(|line| *line == "start").count(),
        1,
        "both walks meet the one engine process: {recorded:?}"
    );
    Ok(())
}

/// A `sh` engine serving references and call hierarchy that announces work it never
/// ends; each start appends one line to the file its first argument names.
#[cfg(unix)]
const ANALYZING_CALL_HIERARCHY_ENGINE: &str = r#"echo start >> "$1"
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true,\"callHierarchyProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}' ;;
    *'"id":'*) frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}" ;;
  esac
done
"#;

/// An outgoing walk whose engine still reads analyzing when its wait is spent
/// retains its static callee and reuses the engine session on the next walk.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_outgoing_past_the_readiness_timeout_warns_and_keeps_the_engine()
-> TestResult {
    let engine = tempfile::tempdir()?;
    let script = engine.path().join("engine.sh");
    let starts = engine.path().join("starts.log");
    std::fs::write(&script, ANALYZING_CALL_HIERARCHY_ENGINE)?;
    let configuration = format!(
        "[server]\nreadiness_timeout = \"1s\"\n\n\
         [languages.rust.lsp]\ncommand = [\"sh\", \"{}\", \"{}\"]\n",
        script.display(),
        starts.display()
    );
    let (_directory, client, _server_task) = served_workspace(
        &[
            ("Cargo.toml", RUST_LIBRARY),
            (
                "lib.rs",
                "pub fn beacon() {}\n\npub fn caller() {\n    beacon();\n}\n",
            ),
        ],
        Some(configuration),
    )
    .await?;
    call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &json!({"query": "caller"})),
    )
    .await?;
    let started_lines = || std::fs::read_to_string(&starts).map_or(0, |text| text.lines().count());
    let mut starts_after = Vec::new();
    for _walk in 0..2 {
        let started = std::time::Instant::now();
        let (structured, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
            &client,
            tool_request(
                "search_retrieval",
                &json!({"traversal": {
                    "seed": captured_seed(&client, "caller", "lib.rs").await?, "direction": "out"
                }}),
            ),
        ))
        .await?;
        let elapsed = started.elapsed();
        eprintln!("outgoing walk: elapsed={elapsed:?} answer={structured}");
        assert_eq!(symbol_names(&structured), ["beacon"], "{structured}");
        let warning = &warnings[0];
        assert_eq!(
            warning["code"],
            json!("engine_analysis_unavailable"),
            "{structured}"
        );
        assert!(
            warning["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("readiness_timeout")),
            "{structured}"
        );
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
        starts_after.push(started_lines());
    }
    assert_eq!(
        starts_after,
        [1, 1],
        "both walks meet the one engine process"
    );

    client.cancel().await?;
    Ok(())
}

/// The edge graph serves the project alone, and package facts come from the
/// global index, so a `global` search leaves a walk nothing to run over and refuses naming
/// `traversal`.
#[tokio::test]
async fn a_global_search_with_traversal_refuses_invalid_request() -> TestResult {
    let (_directory, client, _server_task) = served_workspace(ENGINELESS_FILES, None).await?;
    call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &json!({"query": "beacon"})),
    )
    .await?;

    let failure = failed_call(
        client
            .call_tool(tool_request(
                "search_retrieval",
                &json!({
                    "query": "beacon",
                    "scope": "global",
                    "traversal": {"seed": captured_seed(&client, "beacon", "lib.rs").await?}
                }),
            ))
            .await,
    )?;
    assert_eq!(failure.code, ErrorCode::InvalidRequest, "{}", failure.text);
    assert!(
        failure.message.contains("traversal"),
        "the refusal names the field: {}",
        failure.message
    );

    client.cancel().await?;
    Ok(())
}

/// The `[global]` table pointing at `endpoint`, with bounds a loopback fixture meets.
fn global_table(endpoint: &str) -> String {
    format!(
        "[global]\nenabled = true\nendpoint = \"{endpoint}\"\nattempts = 1\n\
         request_timeout = \"10s\"\nconnect_timeout = \"5s\"\n"
    )
}

/// The fixture global API holding the Python collection the callee walks name.
async fn python_global_api() -> TestResult<global_api::GlobalFixture> {
    Ok(
        global_api::GlobalFixture::start_with(global_api::FixtureOptions {
            python_collection: true,
            ..global_api::FixtureOptions::default()
        })
        .await?,
    )
}

/// The declaration requests the fixture received.
async fn declaration_requests(fixture: &global_api::GlobalFixture) -> Vec<Value> {
    fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| {
            request.uri.ends_with("/sources")
                && request
                    .body
                    .as_ref()
                    .is_some_and(|body| body.get("positions").is_some())
        })
        .filter_map(|request| request.body)
        .collect()
}

/// The hit whose symbol `name` names, with its identity, unit, and the edge reaching it.
fn callee_hit(structured: &Value, name: &str) -> TestResult<Value> {
    results(structured)
        .into_iter()
        .find(|hit| hit["hit"]["symbol"]["name"] == json!(name))
        .ok_or_else(|| format!("{name} must be a hit: {structured}").into())
}

/// Follows the dependency hit `hit` through `symbols` with its public address and the
/// collected source of the release it names: one candidate, `greet`'s exact source, and
/// its bytes.
async fn read_dependency_hit(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    hit: &Value,
) -> TestResult {
    let (manager, name, version) = global_api::GREETING;
    let package = rift_protocol::identity::SourceAddress::parse(&format!(
        "rift://source?namespace={manager}&registry=pypi.org&package={name}&revision={version}&path=greeting/core.py"
    ))?;
    let declaration = "def greet(name: str) -> str:\n    return name";
    let id = hit["hit"]["symbol"]["fqdn"]
        .as_str()
        .ok_or("hit identity")?;
    let candidate = workspace_client::follow_release_symbol(
        client,
        id,
        &package,
        &package,
        0..declaration.len() as u64,
        declaration,
    )
    .await?;
    assert_eq!(candidate["symbol"]["name"], "greet", "{candidate}");
    assert_eq!(candidate["symbol"]["kind"], "function", "{candidate}");
    assert_eq!(
        candidate["sources"][0]["origin"]["package"], hit["hit"]["symbol"]["origin"]["package"],
        "{candidate}"
    );
    Ok(())
}

/// A standard library callee's position goes to the global API as `stdlib/python` at the
/// release the resolution served, at typeshed's own path, and the answered declaration ends
/// the edge: the callee is a hit addressed by its unit, and nothing drops.
#[tokio::test]
async fn search_traversal_outgoing_names_a_standard_library_callee_by_its_global_id() -> TestResult
{
    let fixture = python_global_api().await?;
    let configuration = format!("{}\n{OUTGOING_ENGINE}", global_table(&fixture.endpoint));
    let (_directory, client, _server_task) = workspace_client::served_prepared_workspace(
        OUTGOING_FILES,
        Some(configuration),
        python_runtime_environment::prepare,
    )
    .await?;

    let (counted, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": {
                    "seed": captured_seed(&client, "counted", "extra.py").await?, "direction": "out"
                }
            }),
        ),
    ))
    .await?;
    assert_eq!(
        symbol_names(&counted),
        ["LIMIT", "leaf", "len"],
        "{counted}"
    );
    let len = callee_hit(&counted, "len")?;
    let id = global_api::named_identity(&global_api::NAMED_POSITIONS[0]);
    assert_eq!(len["hit"]["symbol"]["fqdn"], json!(id), "{len}");
    assert_eq!(len["hit"]["symbol"]["kind"], json!("function"), "{len}");
    assert_eq!(
        len["hit"]["symbol"]["origin"],
        json!({
            "location": "stdlib", "source_kind": "authored",
            "runtime": {"runtime": "cpython", "version": global_api::python_runtime::VERSION}
        }),
        "{len}"
    );
    assert_eq!(
        len["unit"],
        json!(global_api::named_unit(&global_api::NAMED_POSITIONS[0])),
        "{len}"
    );
    assert!(len["path"].is_null() && len["range"].is_null(), "{len}");
    assert_eq!(len["distance"], json!(1), "{len}");
    let hop = &len["traversal_path"][0]["edge"];
    assert_eq!(
        hop["from"],
        json!(captured_seed(&client, "counted", "extra.py").await?)
    );
    assert_eq!(hop["to"], json!(id), "{len}");
    assert_eq!(hop["kinds"], json!(["calls"]), "{len}");
    assert!(warnings.is_empty(), "{counted}");

    let requests = declaration_requests(&fixture).await;
    assert_eq!(requests.len(), 1, "one request per walk: {requests:?}");
    let positions = requests[0]["positions"]
        .as_array()
        .ok_or("the request carries positions")?;
    assert_eq!(positions.len(), 1, "{requests:?}");
    assert_eq!(
        positions[0]["unit"],
        json!(global_api::named_source(&global_api::NAMED_POSITIONS[0]))
    );

    let runtime_source = global_api::named_source(&global_api::NAMED_POSITIONS[0]);
    let stub_requests: Vec<Value> = fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| request.uri.ends_with("/sources"))
        .filter_map(|request| request.body)
        .filter(|body| {
            body["uri"]
                .as_str()
                .and_then(|uri| rift_protocol::identity::SourceAddress::parse(uri).ok())
                .is_some_and(|uri| uri.without_range() == runtime_source)
        })
        .collect();
    assert_eq!(
        stub_requests.len(),
        1,
        "one stub contributions read: {stub_requests:?}"
    );
    let selected = rift_protocol::identity::SourceAddress::parse(
        stub_requests[0]["uri"].as_str().ok_or("source URI")?,
    )?;
    assert_eq!(
        selected.selector("revision"),
        Some(global_api::PYTHON_STANDARD_LIBRARY.2)
    );
    assert_eq!(
        selected.namespace(),
        rift_protocol::identity::SourceNamespace::Stdlib
    );
    assert_eq!(selected.selector("runtime"), Some("cpython"));
    assert!(selected.range().is_some());

    client.cancel().await?;
    Ok(())
}

/// `greeting` 1.0.0 as `uv sync` installs it into the workspace's own `.venv`, with the
/// lockfile naming it and a module calling both its functions.
#[cfg(unix)]
const INSTALLED_FILES: &[(&str, &str)] = &[
    (
        "pyproject.toml",
        "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"greeting\"]\n[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['app']\n",
    ),
    (
        "uv.lock",
        "version = 1\n\n\
         [[package]]\nname = \"app\"\nversion = \"0.1.0\"\nsource = { editable = \".\" }\n\n\
         [[package]]\nname = \"greeting\"\nversion = \"1.0.0\"\n\
         source = { registry = \"https://pypi.org/simple\" }\n",
    ),
    (
        ".venv/pyvenv.cfg",
        "home = /usr/bin\nversion_info = 3.12.4\n",
    ),
    (
        ".venv/lib/python3.12/site-packages/greeting/__init__.py",
        "from greeting.core import greet, quiet\n",
    ),
    (
        ".venv/lib/python3.12/site-packages/greeting/core.py",
        "def greet(name: str) -> str:\n    return name\n\n\ndef quiet() -> None:\n    return None\n",
    ),
    (
        ".venv/lib/python3.12/site-packages/greeting-1.0.0.dist-info/RECORD",
        "greeting/__init__.py,,\ngreeting/core.py,,\ngreeting-1.0.0.dist-info/RECORD,,\n",
    ),
    (
        "app.py",
        "from greeting.core import greet, quiet\n\n\n\
         def hello() -> str:\n    quiet()\n    return greet(\"rift\")\n",
    ),
];

/// A dependency callee's file below the package's import folder in `.venv` addresses the
/// package at its locked version, at its installed path, so the global API names `greet`;
/// `quiet`, a position it answers no declaration at, drops and is counted.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_outgoing_names_a_dependency_callee_and_counts_one_answered_none()
-> TestResult {
    let fixture = python_global_api().await?;
    let configuration = format!(
        "[source]\nexclude = [\".venv/**\"]\n\n{}\n{OUTGOING_ENGINE}",
        global_table(&fixture.endpoint)
    );
    let (_directory, client, _server_task) =
        served_workspace(INSTALLED_FILES, Some(configuration)).await?;

    let request = json!({"include":{"source": true}, "max_results":1,
        "traversal": { "seed": captured_seed(&client, "hello", "app.py").await?, "direction": "out" }
    });
    let (hello, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request("search_retrieval", &request),
    ))
    .await?;
    assert_eq!(symbol_names(&hello), ["greet"], "{hello}");
    let greet = callee_hit(&hello, "greet")?;
    read_dependency_hit(&client, &greet).await?;
    assert_eq!(
        greet["hit"]["symbol"]["fqdn"],
        json!(global_api::named_identity(&global_api::NAMED_POSITIONS[1])),
        "{greet}"
    );
    assert_eq!(greet["hit"]["symbol"]["kind"], json!("function"), "{greet}");
    assert_eq!(
        greet["hit"]["symbol"]["origin"],
        json!({
            "location": "dependency",
            "package": {"manager": "pypi", "registry": "pypi.org", "name": "greeting", "version": "1.0.0"},
            "source_kind": "authored"
        }),
        "{greet}"
    );
    assert_eq!(
        greet["unit"],
        json!(global_api::named_unit(&global_api::NAMED_POSITIONS[1])),
        "{greet}"
    );

    assert_eq!(
        warnings.as_slice(),
        [json!({
            "code": "callees_dropped",
            "callees": 1,
            "detail": "the language engine named callees outside the project and every \
                       installed package, or at a position the global index answered no \
                       declaration at, so the walk carries no edge to them"
        })],
        "{hello}"
    );

    let requests = declaration_requests(&fixture).await;
    let mut asked: Vec<(String, u64)> = requests
        .iter()
        .flat_map(|request| request["positions"].as_array().cloned().unwrap_or_default())
        .map(|position| {
            (
                position["unit"].as_str().unwrap_or_default().to_owned(),
                position["line"].as_u64().unwrap_or(u64::MAX),
            )
        })
        .collect();
    asked.sort();
    assert_eq!(
        asked,
        [
            (
                global_api::named_source(&global_api::NAMED_POSITIONS[1]).to_string(),
                0
            ),
            (
                global_api::named_source(&global_api::NAMED_POSITIONS[1]).to_string(),
                4
            ),
        ],
        "each callee's position at its installed path, in one request: {requests:?}"
    );
    assert_eq!(requests.len(), 1, "one request per walk: {requests:?}");

    client.cancel().await?;
    Ok(())
}

/// `greeting` 1.0.0 installed into `.venv` after the first walk, as `uv sync` installs
/// it from the unchanged `uv.lock`: the files `INSTALLED_FILES` holds below
/// `site-packages`.
#[cfg(unix)]
fn installed_after(path: &str) -> bool {
    path.starts_with(".venv/lib/python3.12/site-packages/greeting")
}

/// A distribution `uv sync` installs into the existing `.venv` without touching `uv.lock`
/// reaches the next walk: the engine resolves the import, and the dependency context
/// locates the package it lands in, so the callee is named rather than dropped.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_outgoing_names_a_callee_installed_after_the_first_walk() -> TestResult {
    let fixture = python_global_api().await?;
    let configuration = format!(
        "[source]\nexclude = [\".venv/**\"]\n\n{}\n{OUTGOING_ENGINE}",
        global_table(&fixture.endpoint)
    );
    let mut before: Vec<(&str, &str)> = INSTALLED_FILES
        .iter()
        .copied()
        .filter(|(path, _)| !installed_after(path))
        .collect();
    before.push((".venv/lib/python3.12/site-packages/_virtualenv.py", ""));
    let (directory, client, _server_task) = served_workspace(&before, Some(configuration)).await?;
    let walk = json!({
        "traversal": { "seed": captured_seed(&client, "hello", "app.py").await?, "direction": "out" }
    });

    let first = call_retrying_acceptance(&client, tool_request("search_retrieval", &walk)).await?;
    assert!(
        symbol_names(&first).is_empty(),
        "nothing installed resolves: {first}"
    );

    for (path, content) in INSTALLED_FILES
        .iter()
        .filter(|(path, _)| installed_after(path))
    {
        let file = directory.path().join(path);
        std::fs::create_dir_all(file.parent().ok_or("an installed file has a folder")?)?;
        std::fs::write(file, content)?;
    }
    let second = call_retrying_acceptance(&client, tool_request("search_retrieval", &walk)).await?;
    assert_eq!(symbol_names(&second), ["greet"], "{second}");
    let greet = callee_hit(&second, "greet")?;
    assert_eq!(
        greet["hit"]["symbol"]["fqdn"],
        json!(global_api::named_identity(&global_api::NAMED_POSITIONS[1])),
        "{greet}"
    );
    assert_eq!(
        greet["hit"]["symbol"]["origin"]["location"],
        json!("dependency"),
        "{greet}"
    );

    client.cancel().await?;
    Ok(())
}

/// A global API that refuses the connection names no callee: every package callee drops,
/// and the answer carries the typed warning naming the failure.
#[tokio::test]
async fn search_traversal_outgoing_over_an_unavailable_global_api_drops_package_callees()
-> TestResult {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let configuration = format!(
        "{}\n{OUTGOING_ENGINE}",
        global_table(&format!("http://127.0.0.1:{port}/rift/rest"))
    );
    let (_directory, client, _server_task) = workspace_client::served_prepared_workspace(
        OUTGOING_FILES,
        Some(configuration),
        python_runtime_environment::prepare,
    )
    .await?;

    let (counted, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": {
                    "seed": captured_seed(&client, "counted", "extra.py").await?, "direction": "out"
                }
            }),
        ),
    ))
    .await?;
    assert_eq!(symbol_names(&counted), ["LIMIT", "leaf"], "{counted}");
    let codes: Vec<&Value> = warnings.iter().map(|warning| &warning["code"]).collect();
    assert_eq!(
        codes,
        [&json!("callees_dropped"), &json!("global_api_unavailable")],
        "{counted}"
    );

    client.cancel().await?;
    Ok(())
}

/// Captured runtime sources name targets without a global collection, beside local calls.
/// Known calls support negative answers; uncaptured continuations remain incomplete.
#[tokio::test]
async fn search_calls_keep_local_and_captured_runtime_targets_without_a_global_collection()
-> TestResult {
    let configuration = format!("[global]\nenabled = false\n{OUTGOING_ENGINE}");
    let (_directory, client, _server_task) = workspace_client::served_prepared_workspace(
        OUTGOING_FILES,
        Some(configuration),
        python_runtime_environment::prepare,
    )
    .await?;
    let caller = captured_seed(&client, "counted", "extra.py").await?;
    let leaf = captured_seed(&client, "leaf", "graph.py").await?;
    for query in [
        format!("ASK {{ <{caller}> :calls <{leaf}> }}"),
        format!("ASK {{ <{caller}> :calls ?t FILTER(?t IN (<{leaf}>)) }}"),
    ] {
        let answer =
            call_retrying_acceptance(&client, tool_request("search", &json!({"query":query})))
                .await?;
        assert_eq!(
            answer["answer"],
            json!({"result":"boolean","value":true}),
            "{answer}"
        );
    }
    let answer = call_retrying_acceptance(
        &client,
        tool_request(
            "search",
            &json!({"query":format!("SELECT ?t {{ <{caller}> :calls ?t }}")}),
        ),
    )
    .await?;
    let targets = workspace_client::query::rows(&answer)?
        .iter()
        .map(|row| workspace_client::query::iri(row, "t"))
        .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
    assert_eq!(
        targets,
        std::collections::BTreeSet::from([
            leaf.as_str(),
            "rift://symbol/stdlib/cpython/~/python/builtins#len"
        ]),
        "{answer}"
    );
    let absent = call_retrying_acceptance(
        &client,
        tool_request("search", &json!({"query":format!("ASK {{ <{caller}> :calls <rift://symbol/local/~/python/absent> }}")})),
    )
    .await?;
    assert_eq!(
        absent["answer"],
        json!({"result":"boolean","value":false}),
        "{absent}"
    );
    let continuation = call_retrying_acceptance(
        &client,
        tool_request("search", &json!({"query":format!("ASK {{ <{caller}> :calls ?t FILTER NOT EXISTS {{ ?t :calls ?other }} }}")})),
    )
    .await?;
    assert_eq!(continuation["reason"], "no_results_found", "{continuation}");
    client.cancel().await?;
    Ok(())
}

/// A global API whose capabilities leave out the declarations feature names no callee:
/// every package callee drops, the answer names the feature the global API lacks, and no
/// declarations request is sent.
#[tokio::test]
async fn search_traversal_outgoing_over_a_global_api_without_declarations_drops_package_callees()
-> TestResult {
    let fixture = global_api::GlobalFixture::start_with(global_api::FixtureOptions {
        python_collection: true,
        withheld_features: &["declarations"],
        ..global_api::FixtureOptions::default()
    })
    .await?;
    let configuration = format!("{}\n{OUTGOING_ENGINE}", global_table(&fixture.endpoint));
    let (_directory, client, _server_task) = workspace_client::served_prepared_workspace(
        OUTGOING_FILES,
        Some(configuration),
        python_runtime_environment::prepare,
    )
    .await?;

    let (counted, warnings) = ReadDiagnostics::observe(call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": {
                    "seed": captured_seed(&client, "counted", "extra.py").await?, "direction": "out"
                }
            }),
        ),
    ))
    .await?;
    assert_eq!(symbol_names(&counted), ["LIMIT", "leaf"], "{counted}");

    assert_eq!(warnings[0]["code"], json!("callees_dropped"), "{counted}");
    assert_eq!(
        warnings[1]["warning_code"],
        json!("feature_unavailable"),
        "{counted}"
    );
    let detail = warnings[1]["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("`declarations`"), "{counted}");
    assert!(declaration_requests(&fixture).await.is_empty());

    client.cancel().await?;
    Ok(())
}

/// A `sh` engine serving Python call hierarchy that negotiates no position encoding, so
/// it counts in UTF-16. It begins and ends its work at start, prepares `hello` in the
/// requested document, and names one callee: `greet`, in the `greeting` package
/// [`INSTALLED_FILES`] installs, at its installed path below the workspace.
#[cfg(unix)]
const UTF16_CALLS_ENGINE: &str = r#"frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in *'"uri":"'*) uri=${body#*\"uri\":\"}; uri=${uri%%\"*} ;; *) uri= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"callHierarchyProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}'
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"end"}}}' ;;
    *'"method":"textDocument/prepareCallHierarchy"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"name\":\"hello\",\"kind\":12,\"uri\":\"$uri\",\"range\":{\"start\":{\"line\":3,\"character\":0},\"end\":{\"line\":5,\"character\":24}},\"selectionRange\":{\"start\":{\"line\":3,\"character\":4},\"end\":{\"line\":3,\"character\":9}}}]}" ;;
    *'"method":"callHierarchy/outgoingCalls"'*)
      core="${uri%/app.py}/.venv/lib/python3.12/site-packages/greeting/core.py"
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"to\":{\"name\":\"greet\",\"kind\":12,\"uri\":\"$core\",\"range\":{\"start\":{\"line\":0,\"character\":0},\"end\":{\"line\":1,\"character\":15}},\"selectionRange\":{\"start\":{\"line\":0,\"character\":4},\"end\":{\"line\":0,\"character\":9}}},\"fromRanges\":[]}]}" ;;
    *'"method":"exit"'*)
      exit 0 ;;
    *'"id":'[0-9]*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}" ;;
  esac
done
"#;

/// A dependency callee an engine counting in UTF-16 names goes to the global API in a
/// request spelling that encoding, and the declaration it answers ends the edge.
#[cfg(unix)]
#[tokio::test]
async fn search_traversal_outgoing_asks_a_utf16_engines_dependency_callee_in_utf16() -> TestResult {
    let fixture = python_global_api().await?;
    let engine = tempfile::tempdir()?;
    let script = engine.path().join("engine.sh");
    std::fs::write(&script, UTF16_CALLS_ENGINE)?;
    let configuration = format!(
        "[source]\nexclude = [\".venv/**\"]\n\n{}\n\
         [languages.python.lsp]\ncommand = [\"sh\", \"{}\"]\nsettle_delay = \"10ms\"\n",
        global_table(&fixture.endpoint),
        script.display()
    );
    let (_directory, client, _server_task) =
        served_workspace(INSTALLED_FILES, Some(configuration)).await?;

    let hello = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({
                "traversal": { "seed": captured_seed(&client, "hello", "app.py").await?, "direction": "out" }
            }),
        ),
    )
    .await?;
    assert_eq!(symbol_names(&hello), ["greet"], "{hello}");
    let greet = callee_hit(&hello, "greet")?;
    assert_eq!(
        greet["hit"]["symbol"]["fqdn"],
        json!(global_api::named_identity(&global_api::NAMED_POSITIONS[1])),
        "{greet}"
    );
    let requests = declaration_requests(&fixture).await;
    assert_eq!(requests.len(), 1, "one request per walk: {requests:?}");
    assert_eq!(requests[0]["position_encoding"], json!("utf-16"));
    assert_eq!(
        requests[0]["positions"],
        json!([{
            "unit": global_api::named_source(&global_api::NAMED_POSITIONS[1]),
            "line": 0,
            "character": 4
        }])
    );

    client.cancel().await?;
    Ok(())
}

/// The `code` the server refuses `arguments` with.
async fn refusal_code(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    arguments: &Value,
) -> TestResult<ErrorCode> {
    Ok(failed_call(
        client
            .call_tool(tool_request("search_retrieval", arguments))
            .await,
    )?
    .code)
}

fn results(structured: &Value) -> Vec<Value> {
    structured["results"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Every symbol hit's `name`, sorted, so a walk's discovery order never makes an assertion
/// flaky.
fn symbol_names(structured: &Value) -> Vec<String> {
    let mut names: Vec<String> = results(structured)
        .iter()
        .filter_map(|hit| hit["hit"]["symbol"]["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    names
}
