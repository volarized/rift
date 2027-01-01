//! The bounds a large workspace meets first, proven through the served surface: the
//! lexical publication, the `[source] workspace_size` key,
//! one file a syntax provider refuses under its own bounds, one file the Contribution
//! contract refuses, and the file bound on `search`'s `paths.force_include`.
//!
//! A workspace past `workspace_size` refuses to build naming the key and its maximum, and
//! the same workspace under the default serves; lowering `workspace_size` on a served
//! workspace fails the rebuild. A read reports indexing progress while the rebuild is
//! pending and the size violation once the rebuild fails.
//! A workspace holding one file past the syntax depth bound still answers
//! `search` from its other file, and from the deep file's text alone; raising
//! `[providers.syntax] max_depth` parses it. A force-included file the
//! Contribution contract refuses is left out, and the answer names it. A
//! `force_include` matching more files than its bound refuses naming the field, the bound,
//! and the count.

use crate::hermetic_search;
use crate::workspace_client;

use std::fs;

use rift_core::constants::FORCE_INCLUDE_FILES_MAX;
use rift_protocol::error::{ErrorCode, RetryDirective};
use serde_json::{Value, json};
use workspace_client::{
    ReadDiagnostics, TestResult, failed_call, served_root_unsettled, served_workspace,
    tool_failure, tool_request,
};

/// Polls of one served answer a test waits on before it gives up: two seconds, at
/// [`ANSWER_POLL`] each.
const ANSWER_ATTEMPTS_MAX: usize = 100;
/// Wait between two polls of a served answer.
const ANSWER_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Text files contributing one lexical unit each.
const UNIT_FILE_COUNT: usize = 1_100;

/// Parenthesis nesting past the shipped syntax depth bound of 512.
const DEEP_NESTING: usize = 600;

/// One normal source file and `UNIT_FILE_COUNT` one-line text files.
fn unit_files() -> Vec<(String, String)> {
    let mut files = vec![("lib.rs".to_owned(), "pub fn beacon() {}\n".to_owned())];
    files.extend(
        (0..UNIT_FILE_COUNT)
            .map(|index| (format!("note-{index:04}.txt"), format!("note {index}\n"))),
    );
    files
}

/// The same files in the borrowed form the served-workspace scaffolding takes.
fn borrowed(files: &[(String, String)]) -> Vec<(&str, &str)> {
    files
        .iter()
        .map(|(name, source)| (name.as_str(), source.as_str()))
        .collect()
}

/// A Rust source whose syntax tree runs deeper than the provider accepts.
fn deep_source() -> String {
    format!(
        "pub fn deep() -> i32 {{ {open}1{close} }}\n",
        open = "(".repeat(DEEP_NESTING),
        close = ")".repeat(DEEP_NESTING),
    )
}

/// The project paths the hits on one search page name.
fn hit_paths(answer: &Value) -> Vec<&str> {
    answer["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|hit| hit["path"].as_str())
        .collect()
}

/// Whether a hit on one search page is the declaration `name` of the file at `path`.
fn declares(answer: &Value, path: &str, name: &str) -> bool {
    answer["results"].as_array().is_some_and(|hits| {
        hits.iter()
            .any(|hit| hit["path"] == path && hit["hit"]["symbol"]["name"] == name)
    })
}

/// One search page for `query`, as the structured content the tool answers with.
async fn search_page(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    query: &str,
) -> TestResult<Value> {
    let answer = client
        .call_tool(tool_request("search_retrieval", &json!({"query": query})))
        .await?;
    answer
        .structured_content
        .ok_or_else(|| "search answers with structured content".into())
}

/// Polls `search` for `query` under a bound until `accept` takes the answer.
async fn search_until(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    query: &str,
    what: &str,
    accept: impl FnMut(&Value, &[Value]) -> bool,
) -> TestResult<Value> {
    let mut diagnostics = ReadDiagnostics::capture()?;
    search_until_under(&mut diagnostics, client, query, what, accept).await
}

/// Polls as [`search_until`] does, reading the warnings of a recorder the caller installed.
async fn search_until_under(
    diagnostics: &mut ReadDiagnostics,
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    query: &str,
    what: &str,
    mut accept: impl FnMut(&Value, &[Value]) -> bool,
) -> TestResult<Value> {
    let mut answer = search_page(client, query)
        .await
        .map_err(|error| format!("{what}. The first search failed with {error}"))?;
    let mut warnings = diagnostics.take()?;
    for _attempt in 0..ANSWER_ATTEMPTS_MAX {
        if accept(&answer, &warnings) {
            return Ok(answer);
        }
        tokio::time::sleep(ANSWER_POLL).await;
        answer = search_page(client, query).await.map_err(|error| {
            format!("{what}. Search failed with {error}. Last answer {answer:#}. Last warnings {warnings:?}")
        })?;
        warnings = diagnostics.take()?;
    }
    Err(format!("{what}. Last answer {answer:#}. Last warnings {warnings:?}").into())
}

#[tokio::test]
async fn a_growing_workspace_keeps_its_lexical_units() -> TestResult {
    let files = unit_files();
    let (directory, client, server_task) = served_workspace(&borrowed(&files), None).await?;
    let answer = search_page(&client, "beacon").await?;
    assert!(hit_paths(&answer).contains(&"lib.rs"), "{answer:#}");
    fs::write(
        directory.path().join("added.rs"),
        "pub fn lighthouse() {}\n",
    )?;
    let updated = search_until(
        &client,
        "lighthouse",
        "added source never answered",
        |answer, _| hit_paths(answer).contains(&"added.rs"),
    )
    .await?;
    assert!(hit_paths(&updated).contains(&"added.rs"), "{updated:#}");
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_workspace_serves_all_lexical_files() -> TestResult {
    let files = unit_files();
    let (_directory, client, server_task) = served_workspace(&borrowed(&files), None).await?;

    let answer = search_page(&client, "beacon").await?;
    assert!(hit_paths(&answer).contains(&"lib.rs"), "{answer:#}");

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_file_past_a_syntax_bound_answers_by_its_text_and_the_rest_serves() -> TestResult {
    let deep = deep_source();
    let (_directory, client, server_task) = served_workspace(
        &[
            ("src/lib.rs", "pub fn beacon() {}\n"),
            ("src/deep.rs", deep.as_str()),
        ],
        None,
    )
    .await?;

    let kept = search_page(&client, "beacon").await?;
    assert!(hit_paths(&kept).contains(&"src/lib.rs"), "{kept:#}");
    let held = search_until(
        &client,
        "deep",
        "the deep file's text never answered search",
        |answer, _| hit_paths(answer).contains(&"src/deep.rs"),
    )
    .await?;
    assert!(
        !declares(&held, "src/deep.rs", "deep"),
        "no declaration of the deep file is extracted: {held:#}"
    );

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_raised_providers_syntax_bound_parses_the_file_the_default_refuses() -> TestResult {
    let deep = deep_source();
    let (_directory, client, server_task) = served_workspace(
        &[
            ("src/lib.rs", "pub fn beacon() {}\n"),
            ("src/deep.rs", deep.as_str()),
        ],
        Some("[providers.syntax]\nmax_depth = 2048\n".to_owned()),
    )
    .await?;

    let answer = search_until(
        &client,
        "deep",
        "the deep file's declaration never answered search",
        |answer, _| declares(answer, "src/deep.rs", "deep"),
    )
    .await?;
    assert!(
        declares(&answer, "src/deep.rs", "deep"),
        "the raised depth bound parses the deep file: {answer:#}"
    );

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Whether the request logged a `source_unavailable` warning naming `path`.
fn names_unavailable(warnings: &[Value], path: &str) -> bool {
    let unit = format!("rift://source?namespace=local&path={path}");
    warnings
        .iter()
        .any(|warning| warning["code"] == "source_unavailable" && warning["unit"] == unit)
}

/// `search` with `paths.force_include` naming a binary file the walk skipped
/// answers from the other file, with the refused file named in a
/// `source_unavailable` warning, instead of failing the request. A plain search carries
/// no such warning: the file is left out by the on-demand index alone.
#[tokio::test]
async fn a_force_included_file_the_contract_refuses_is_left_out_and_the_answer_warns() -> TestResult
{
    let refused = "pub fn refused() {}\0\n";
    let (_directory, client, server_task) = served_workspace(
        &[
            (".gitignore", "src/wide.rs\n"),
            ("src/lib.rs", "pub fn beacon() {}\n"),
            ("src/wide.rs", refused),
        ],
        None,
    )
    .await?;

    let mut diagnostics = ReadDiagnostics::capture()?;
    let plain = search_page(&client, "beacon").await?;
    assert!(hit_paths(&plain).contains(&"src/lib.rs"), "{plain:#}");
    assert!(
        !names_unavailable(&diagnostics.take()?, "src/wide.rs"),
        "the walk never reaches the ignored file: {plain:#}"
    );

    let forced = client
        .call_tool(tool_request(
            "search_retrieval",
            &json!({"query": "beacon", "paths": {"force_include": ["src/wide.rs"]}}),
        ))
        .await?;
    let forced = forced
        .structured_content
        .ok_or("search answers with structured content")?;
    assert!(hit_paths(&forced).contains(&"src/lib.rs"), "{forced:#}");
    assert!(
        names_unavailable(&diagnostics.take()?, "src/wide.rs"),
        "the answer names the refused file: {forced:#}"
    );

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// Text files whose bytes together pass the smallest `workspace_size` acceptance admits.
const WORKSPACE_FILE_COUNT: usize = 17;

/// Bytes each of those files holds: one MiB, under every language's per-file bound.
const WORKSPACE_FILE_BYTES: usize = 1 << 20;

/// The smallest `workspace_size` acceptance admits, on its own table.
const WORKSPACE_SIZE_CONFIGURATION: &str = "[source]\nworkspace_size = \"16mb\"\n";

/// Writes the phase before awaiting it so an outer test timeout keeps the last step.
async fn workspace_size_phase<T, E: std::fmt::Display>(
    phase: &str,
    observed: &str,
    action: impl Future<Output = Result<T, E>>,
) -> TestResult<T> {
    eprintln!("{phase}. Last observed {observed}");
    action
        .await
        .map_err(|error| format!("{phase}. {error}").into())
}

/// One normal source file and `WORKSPACE_FILE_COUNT` text files of `WORKSPACE_FILE_BYTES`
/// each.
fn workspace_files() -> Vec<(String, String)> {
    let mut files = vec![("lib.rs".to_owned(), "pub fn beacon() {}\n".to_owned())];
    let line = "bulk text line\n";
    let body = line.repeat(WORKSPACE_FILE_BYTES / line.len());
    files.extend(
        (0..WORKSPACE_FILE_COUNT).map(|index| (format!("bulk-{index:02}.txt"), body.clone())),
    );
    files
}

/// Wait for the first build or a rebuild to report its size violation.
async fn workspace_size_refusal(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> TestResult<workspace_client::ToolFailure> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let params = tool_request("search_retrieval", &json!({"query": "beacon"}));
    loop {
        let result = tokio::time::timeout_at(deadline, client.call_tool(params.clone())).await??;
        if result.is_error == Some(true) {
            let failure = tool_failure(&result)?;
            if failure.message.contains("source.workspace_size") {
                return Ok(failure);
            }
            if failure.retry != RetryDirective::SameRequest {
                return Err(format!("unexpected failure: {}", failure.text).into());
            }
        }
        tokio::time::sleep(ANSWER_POLL).await;
    }
}

#[tokio::test]
async fn a_workspace_past_workspace_size_refuses_to_build_naming_the_key() -> TestResult {
    let directory = tempfile::tempdir()?;
    for (name, source) in workspace_files() {
        fs::write(directory.path().join(name), source)?;
    }
    let mut configuration = hermetic_search::HERMETIC_TABLES.to_owned();
    configuration.push_str(WORKSPACE_SIZE_CONFIGURATION);
    fs::write(directory.path().join("rift.toml"), configuration)?;

    let (client, server_task) = served_root_unsettled(directory.path()).await?;
    let refusal = workspace_size_refusal(&client).await?;
    let refused_path = directory.path().canonicalize()?.join("bulk-16.txt");
    assert!(
        refusal.message
            == format!(
                "workspace source bytes exceed their accepted limit of 16777216: field source.workspace_size, observed 17825775, path {}; reduce workspace source bytes below 16777216 and retry",
                refused_path.display()
            ),
        "the read refusal must retain its exact bound and path: {}",
        refusal.message
    );
    assert_eq!(refusal.code, ErrorCode::LimitExceeded, "{}", refusal.text);
    assert_eq!(refusal.retry, RetryDirective::Never, "{}", refusal.text);
    assert!(
        refusal
            .text
            .contains("limit source.workspace_size: 17825775 over 16777216"),
        "the refusal must carry exact bound evidence: {}",
        refusal.text
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn the_same_workspace_serves_under_the_default_workspace_size_and_a_change_rebuilds()
-> TestResult {
    let mut files = workspace_files();
    // Leave room for rift.toml in the first 16 MiB. The last file crosses the bound.
    files[1].1.truncate(WORKSPACE_FILE_BYTES - 1024);
    let timeouts = "[server.timeouts]\nindex = \"1s\"\n".to_owned();
    let (directory, client, server_task) = workspace_size_phase(
        "Waiting for workspace startup under the default workspace_size",
        "workspace file contents prepared",
        Box::pin(served_workspace(&borrowed(&files), Some(timeouts))),
    )
    .await?;

    let search = tool_request("search_retrieval", &json!({"query": "beacon"}));
    let answer = workspace_size_phase(
        "Waiting for search under the default workspace_size",
        "workspace startup completed",
        workspace_client::call_retrying_acceptance(&client, search.clone()),
    )
    .await?;
    assert!(hit_paths(&answer).contains(&"lib.rs"), "{answer:#}");

    // Keep the rebuild pending for the first read, even on a fast machine.
    let (release, wait) = std::sync::mpsc::channel();
    rift_index::on_catalog_read(
        &directory.path().join("bulk-00.txt"),
        Box::new(move || {
            let _ = wait.recv_timeout(std::time::Duration::from_secs(30));
        }),
    );
    let configuration = directory.path().join("rift.toml");
    let original = fs::read_to_string(&configuration)?;
    eprintln!("Lowering workspace_size in rift.toml. Default search returned lib.rs");
    fs::write(
        &configuration,
        format!("{original}{WORKSPACE_SIZE_CONFIGURATION}"),
    )?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let refusal = loop {
        let answer = tokio::time::timeout_at(deadline, client.call_tool(search.clone())).await??;
        if answer.is_error == Some(true) {
            break tool_failure(&answer)?;
        }
        tokio::time::sleep(ANSWER_POLL).await;
    };
    assert_eq!(
        refusal.code,
        ErrorCode::TemporarilyUnavailable,
        "{}",
        refusal.text
    );
    assert!(refusal.message.contains("index"), "{}", refusal.text);
    assert!(refusal.message.contains("ms"), "{}", refusal.text);

    release.send(())?;
    let refusal = workspace_size_refusal(&client).await?;
    assert_eq!(refusal.code, ErrorCode::LimitExceeded, "{}", refusal.text);
    assert_eq!(refusal.retry, RetryDirective::Never, "{}", refusal.text);
    assert!(refusal.message.contains("16777216"), "{}", refusal.text);
    assert!(refusal.message.contains("bulk-16.txt"), "{}", refusal.text);

    fs::write(&configuration, original)?;
    // The failed build remains visible until the watcher publishes the restored project.
    let probe = tool_request("search", &json!({"query": "ASK {}"}));
    for _attempt in 0..ANSWER_ATTEMPTS_MAX {
        let answer = client.call_tool(probe.clone()).await?;
        if answer.is_error != Some(true) {
            break;
        }
        let pending = tool_failure(&answer)?;
        assert_eq!(pending.message, refusal.message, "{}", pending.text);
        tokio::time::sleep(ANSWER_POLL).await;
    }
    let restored = workspace_client::call_retrying_acceptance(&client, search).await?;
    assert!(hit_paths(&restored).contains(&"lib.rs"), "{restored:#}");

    workspace_size_phase(
        "Waiting for the workspace client to cancel",
        "restored search returned lib.rs",
        client.cancel(),
    )
    .await?;
    workspace_size_phase(
        "Waiting for the workspace server to stop",
        "workspace client cancelled",
        server_task,
    )
    .await?;
    Ok(())
}

/// Text files below `extra/`, two past the file bound one `paths.force_include` may reach.
const FORCE_INCLUDE_FILE_COUNT: usize = FORCE_INCLUDE_FILES_MAX + 2;

/// One normal source file, a `.gitignore` leaving `extra/` out of the index, and
/// `FORCE_INCLUDE_FILE_COUNT` one-line text files below it.
fn force_include_files() -> Vec<(String, String)> {
    let mut files = vec![
        ("lib.rs".to_owned(), "pub fn beacon() {}\n".to_owned()),
        (".gitignore".to_owned(), "extra/\n".to_owned()),
    ];
    files.extend((0..FORCE_INCLUDE_FILE_COUNT).map(|index| {
        (
            format!("extra/note-{index:04}.txt"),
            format!("note {index}\n"),
        )
    }));
    files
}

/// The `limit` line a refusal of `paths.force_include` must carry.
fn force_include_limit_line() -> String {
    format!("limit paths.force_include: {FORCE_INCLUDE_FILE_COUNT} over {FORCE_INCLUDE_FILES_MAX}")
}

#[tokio::test]
async fn a_force_include_past_its_file_bound_refuses_with_the_match_count_as_evidence() -> TestResult
{
    let files = force_include_files();
    let (_directory, client, server_task) = served_workspace(&borrowed(&files), None).await?;

    let refused = client
        .call_tool(tool_request(
            "search_retrieval",
            &json!({ "query": "note", "paths": { "force_include": ["extra/**"] } }),
        ))
        .await;
    let failure = failed_call(refused)?;
    assert_eq!(failure.code, ErrorCode::LimitExceeded, "{}", failure.text);
    assert!(
        failure
            .text
            .lines()
            .any(|line| line == force_include_limit_line()),
        "the refusal must carry the limit line: {}",
        failure.text
    );

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// The force-include request guard applies beside a large indexed match set.
#[tokio::test]
async fn a_force_include_past_its_file_bound_refuses_beside_indexed_matches() -> TestResult {
    let mut files = force_include_files();
    files.extend(
        (0..1_000).map(|index| (format!("note-{index:04}.txt"), format!("note {index}\n"))),
    );
    let (_directory, client, server_task) = served_workspace(&borrowed(&files), None).await?;

    let refused = client
        .call_tool(tool_request(
            "search_retrieval",
            &json!({ "query": "note", "paths": { "force_include": ["extra/**"] } }),
        ))
        .await;
    let failure = failed_call(refused)?;
    assert_eq!(failure.code, ErrorCode::LimitExceeded, "{}", failure.text);
    assert!(
        failure
            .text
            .lines()
            .any(|line| line == force_include_limit_line()),
        "the refusal must carry the limit line: {}",
        failure.text
    );

    client.cancel().await?;
    server_task.await?;
    Ok(())
}
