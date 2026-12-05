//! Live integration: the vector search tier against the real model hub.
//!
//! `RIFT_LIVE_SEARCH=1 cargo test -p rift-mcp --test live_vector_search`
//! runs the suite; without the variable every test skips visibly. This is the
//! one suite that lets a fixture keep the shipped `[search.vector]` table, so
//! it is the one that proves what every other fixture turns off: the weights are
//! acquired from the hub, the published declarations are embedded, and a query
//! sharing no word with the code it describes still reaches it.
//!
//! The suite drives a live rmcp client and reads the tier's `read.warning` records:
//! `local_index_preparing`
//! while files prepare, `lexical_ranking_unavailable` while the lexical lane commits
//! the published tree, then `vector_index_preparing` while declarations are embedded.
//! The served answer carries the resulting search hits.
//!
//! Every wait is bounded and every bound is named below. A hub that is slow or
//! unreachable fails a test with the readiness it reached; no wait here can hang.
//!
//! The serving helper is local rather than `workspace_client`'s, because every
//! fixture that helper lays out carries the table this suite must not have.

mod read_diagnostics;
mod search_live_gate;

use std::error::Error;
use std::fs;
use std::time::{Duration, Instant};

use read_diagnostics::ReadDiagnostics;
use rift_index::WorkspaceIndexLimits;
use rift_mcp::RiftMcp;
use rmcp::ServiceExt as _;
use rmcp::model::CallToolRequestParams;
use rmcp::service::{RoleClient, RunningService};
use search_live_gate::search_live;
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The declaration the paraphrase must reach.
///
/// Its identifiers carry no word of [`PARAPHRASE`], which
/// `assert_shares_no_token` proves rather than asserts by comment, so the
/// lexical tier cannot match it and only an embedding can.
const LIBRARY: &str = "pub fn scale_value(input: f64) -> f64 {\n    input * 2.0\n}\n";

/// A second declaration, so the ranking has more than one candidate to place.
const NEIGHBOUR: &str = "pub fn open_socket(port: u16) -> u16 {\n    port\n}\n";

/// What a caller would ask, in words neither file contains.
const PARAPHRASE: &str = "multiply numeric quantity twice";

/// The cold acquisition's budget.
///
/// The shipped model is roughly 130MB over three files, and a slow link is still
/// expected inside five minutes. A hub slower than this fails the test naming the
/// last warnings it saw.
const COLD_READY_MAX: Duration = Duration::from_mins(5);

/// The warm acquisition's budget.
///
/// A cached revision short-circuits before any request is made, so a second
/// server only loads the weights from disk and embeds the fixture again. One
/// minute is far above that cost and far below any cold download, which is what
/// makes the second wait evidence that nothing was fetched twice.
const WARM_READY_MAX: Duration = Duration::from_mins(1);

/// Wait between two readings of the tier's state.
const READINESS_POLL: Duration = Duration::from_millis(250);

/// The prefix of the server's model preparation refusal.
const VECTOR_PREPARATION_REFUSED: &str = "the vector ranking could not be prepared";

/// Serves one workspace and checks readiness with its server logs.
///
/// The `None` spelling leaves the shipped defaults in place, which is the whole
/// point of this suite; the `Some` spelling is how the control below turns the
/// vector ranking off over the very same files.
async fn ready_workspace(
    files: &[(&str, &str)],
    configuration: Option<&str>,
    budget: Duration,
) -> TestResult<(Value, Duration)> {
    let mut diagnostics =
        ReadDiagnostics::capture_with("rift_mcp::output::warnings=warn,rift_mcp::server=warn")?;
    let directory = tempfile::tempdir()?;
    for (name, source) in files {
        fs::write(directory.path().join(name), source)?;
    }
    if let Some(configuration) = configuration {
        fs::write(directory.path().join("rift.toml"), configuration)?;
    }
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
    let answer = ready_answer(&client, PARAPHRASE, budget, &mut diagnostics).await;
    let cancelled = client.cancel().await;
    let stopped = server_task.await;
    let answer = answer?;
    cancelled?;
    stopped?;
    Ok(answer)
}

/// The fixture both tests serve.
fn workspace() -> [(&'static str, &'static str); 2] {
    [("lib.rs", LIBRARY), ("net.rs", NEIGHBOUR)]
}

/// Runs one `search` and returns its structured result.
async fn search(client: &RunningService<RoleClient, ()>, query: &str) -> TestResult<Value> {
    let arguments = json!({ "query": query })
        .as_object()
        .cloned()
        .ok_or("search arguments are an object")?;
    let request = CallToolRequestParams::new("search_retrieval").with_arguments(arguments);
    let result = client.peer().call_tool(request).await?;
    result
        .structured_content
        .ok_or_else(|| "search must return structured content".into())
}

/// Whether local preparation, the lexical commit, or vector ranking still prevents a
/// complete answer.
fn tier_is_waiting(answer: &Value, warnings: &[Value]) -> bool {
    answer["reason"] == "index_preparing" || warnings.iter().any(is_preparation_warning)
}

/// Whether one warning reports unfinished local preparation, a full-text tier that did
/// not rank the answer, or unfinished vector ranking.
///
/// When the server logs `lexical_ranking_unavailable`, it ranked by identifier matching
/// alone. It did not run the vector ranking and has no vector warning to log.
fn is_preparation_warning(warning: &Value) -> bool {
    matches!(
        warning["code"].as_str(),
        Some("local_index_preparing" | "lexical_ranking_unavailable" | "vector_index_preparing")
    )
}

/// Polls `query` until local preparation, the lexical commit, and vector preparation
/// finish, and returns the answer it settled on together with how long that took.
///
/// The loop runs at most `budget / READINESS_POLL` times, so a hub that never
/// answers spends the budget and fails naming the last warnings it saw. It never
/// waits unbounded.
async fn ready_answer(
    client: &RunningService<RoleClient, ()>,
    query: &str,
    budget: Duration,
    diagnostics: &mut ReadDiagnostics,
) -> TestResult<(Value, Duration)> {
    let started = Instant::now();
    let attempts_max = budget.as_millis() / READINESS_POLL.as_millis();
    let mut last = Value::Null;
    let mut last_warnings = Vec::new();
    for _attempt in 0..attempts_max {
        let answer = search(client, query).await?;
        assert!(answer.get("warnings").is_none(), "{answer:#}");
        let mut load_refusal = None;
        let warnings = diagnostics.take_observing(|record| {
            if record.operation() == "search.prepare"
                && record.message().starts_with(VECTOR_PREPARATION_REFUSED)
            {
                load_refusal = Some(record.fields().to_owned());
            }
        })?;
        if let Some(fields) = load_refusal {
            return Err(format!("{VECTOR_PREPARATION_REFUSED}. Server log {fields}").into());
        }
        if let Some(warning) = warnings
            .iter()
            .find(|warning| warning["code"] == "vector_ranking_unavailable")
        {
            return Err(format!("{VECTOR_PREPARATION_REFUSED}. Server warning {warning}").into());
        }
        if !tier_is_waiting(&answer, &warnings) {
            return Ok((answer, started.elapsed()));
        }
        last = answer;
        last_warnings = warnings;
        tokio::time::sleep(READINESS_POLL).await;
    }
    Err(format!(
        "the vector ranking did not answer within {budget:?}; last answer: {last}; \
         last warnings: {last_warnings:?}"
    )
    .into())
}

/// Proves `query` shares no word with `sources`, so a hit for it cannot have come
/// from the lexical tier.
fn assert_shares_no_token(query: &str, sources: &[(&str, &str)]) {
    for term in query.split_whitespace() {
        let lowered = term.to_lowercase();
        for (name, source) in sources {
            assert!(
                !source.to_lowercase().contains(&lowered),
                "the query must share no word with the code it reaches: \
                 term={lowered} file={name}"
            );
        }
    }
}

/// Whether one answer carries a hit at `path`.
fn reaches(answer: &Value, path: &str) -> bool {
    answer["results"]
        .as_array()
        .is_some_and(|results| results.iter().any(|hit| hit["path"] == json!(path)))
}

/// The control's table: the same files, served with the tier the suite is about
/// turned off.
const VECTOR_DISABLED: &str = "[search.vector]\ndisabled = true\n";

#[test]
fn test_tier_is_waiting_for_empty_and_nonempty_local_preparation() {
    // Issue #509: a partial answer cannot establish completed vector ranking.
    for results in [json!([]), json!([{"path": "lib.rs"}])] {
        let answer = json!({"results": results});
        let warnings = [json!({"code": "local_index_preparing", "prepared": 0})];
        assert!(
            tier_is_waiting(&answer, &warnings),
            "local preparation remains: {answer:#}"
        );
    }
}

#[test]
fn test_tier_is_waiting_for_a_pending_lexical_commit() {
    // A search that meets a pending lexical commit is ranked by identifier matching alone:
    // the store ranked nothing, so the answer carries no vector warning either.
    let answer = json!({"results": []});
    let warnings = [json!({
        "code": "lexical_ranking_unavailable",
        "detail": "the lexical index is still committing tree revision bb5939cd"
    })];
    assert!(
        tier_is_waiting(&answer, &warnings),
        "the lexical commit remains: {answer:#}"
    );
}

#[test]
fn test_tier_is_waiting_for_vector_preparation() {
    let answer = json!({"results": []});
    assert!(
        tier_is_waiting(&answer, &[json!({"code": "vector_index_preparing"})]),
        "vector preparation remains: {answer:#}"
    );
}

#[test]
fn test_tier_is_waiting_accepts_completed_answers_without_vector_warnings() {
    for (answer, warnings) in [
        (json!({"results": []}), vec![]),
        (json!({"results": [{"path": "lib.rs"}]}), vec![]),
        (json!({"results": []}), vec![json!({"code": "stale_index"})]),
    ] {
        assert!(
            !tier_is_waiting(&answer, &warnings),
            "preparation has finished: {answer:#}"
        );
    }
}

#[tokio::test]
async fn a_vector_model_refusal_reports_the_missing_file() -> TestResult {
    const LOCAL_REFUSAL_MAX: Duration = Duration::from_secs(5);
    let configuration = concat!(
        "[dependencies]\nresolution = \"static\"\n",
        "[search.vector.embedding]\nkind = \"directory\"\nmodel = \"weights\"\n",
    );
    let error = ready_workspace(&workspace(), Some(configuration), LOCAL_REFUSAL_MAX)
        .await
        .expect_err("the local model directory holds no model files");
    let detail = error.to_string();
    assert!(detail.starts_with(VECTOR_PREPARATION_REFUSED), "{detail}");
    assert!(
        detail.contains("model directory is missing file"),
        "{detail}"
    );
    assert!(detail.contains("config.json"), "{detail}");
    Ok(())
}

#[tokio::test]
async fn a_paraphrase_reaches_code_it_shares_no_word_with() -> TestResult {
    if !search_live() {
        return Ok(());
    }
    assert_shares_no_token(PARAPHRASE, &workspace());

    // Local preparation and the lexical commit must finish before the disabled-vector
    // control can prove that the same files do not answer the paraphrase through lexical
    // ranking.
    let (lexical_only, _) =
        ready_workspace(&workspace(), Some(VECTOR_DISABLED), WARM_READY_MAX).await?;
    assert!(
        !reaches(&lexical_only, "lib.rs"),
        "a paraphrase must not reach the declaration lexically: {lexical_only:#}"
    );
    let (answer, elapsed) = ready_workspace(&workspace(), None, COLD_READY_MAX).await?;
    assert!(
        reaches(&answer, "lib.rs"),
        "the prepared vector ranking must reach the declaration the paraphrase describes \
         after {elapsed:?}: {answer:#}"
    );
    Ok(())
}

#[tokio::test]
async fn a_second_server_loads_the_cached_weights_instead_of_fetching_them() -> TestResult {
    if !search_live() {
        return Ok(());
    }
    // The first server leaves the revision in the shared cache, whatever the
    // machine already held.
    ready_workspace(&workspace(), None, COLD_READY_MAX).await?;

    // A cached revision short-circuits before any request, so the second server
    // reaches the same state inside a budget no download fits in.
    let (answer, elapsed) = ready_workspace(&workspace(), None, WARM_READY_MAX).await?;
    assert!(
        reaches(&answer, "lib.rs"),
        "the second server must rank through the cached weights: {answer:#}"
    );
    assert!(
        elapsed < WARM_READY_MAX,
        "a cached acquisition must not spend a download's time: {elapsed:?}"
    );
    Ok(())
}
