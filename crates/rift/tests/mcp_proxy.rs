//! Real-binary contract of the `rift mcp` stdio proxy, and the end-to-end
//! lane: a real MCP client, the real `rift` binary run as an agent runs
//! it, a real elected server, and - gated behind `RIFT_ENGINE_LIVE` - a
//! real language engine, over a real temp-directory workspace.
//!
//! Every test drives the compiled `rift` binary as an MCP stdio child
//! against a throwaway workspace fixture. The proxy tests prove election,
//! adoption, sharing, and re-election. The engine test reads incoming references
//! through the proxy and verifies the configured engine starts. The tests
//! serialize on one async mutex: the servers share the
//! loopback election port range. Each fixture's `rift.toml` accepts a
//! 60-second idle timeout as an orphan-safety net, and a drop guard stops
//! any server a failed test leaves behind.
//!
//! **Adding a case to the end-to-end lane.** Lay out a workspace with
//! [`laid_out_workspace`] (files, plus LSP configuration when the case needs
//! one - build it from a fixture in `engine_fixture.rs`/`rust_engine.rs`,
//! following the pattern those two modules already set for rust), connect
//! to it with [`proxy_client`], drive it with [`proxied_call`], and gate
//! the test behind `live_engine_gate::engine_live` when it needs a real
//! engine. `proxy_client` is the one entry point that spawns the real
//! `rift mcp` binary - `relayed_proxy_client` when a case asserts on the
//! proxy's stderr, `raw_proxy` when it asserts on the bytes the proxy writes -
//! and every case shares it: each relays that stderr onto
//! the test's own, so a failed or timed-out case prints it, and no case may
//! spawn a process of its own to stand in for the server or the engine.
//!
//! Every entry point named above lives in `harness.rs`, shared with
//! `end_to_end.rs`; this file's own tests prove election, adoption,
//! sharing, and re-election, and add the few helpers only they use.

#[cfg(unix)]
#[path = "mcp_proxy/dependency_query.rs"]
mod dependency_query;
#[path = "mcp_proxy/primary_root.rs"]
mod primary_root;
#[path = "mcp_proxy/project_folders.rs"]
mod project_folders;
#[path = "mcp_proxy/project_profiles.rs"]
mod project_profiles;
use crate::global_api;
use crate::harness;
use crate::live_engine_gate;
#[cfg(unix)]
#[path = "mcp_proxy/lsp_profiles.rs"]
mod lsp_profiles;
#[cfg(unix)]
#[path = "mcp_proxy/map_recommendations.rs"]
mod map_recommendations;
use crate::rust_engine;
#[path = "../../rift-mcp/tests/surface_corpus.rs"]
mod surface_corpus;
#[path = "../../rift-mcp/tests/text_complete/mod.rs"]
mod text_complete;
use crate::workspace_client;

use std::fmt::Write as _;
use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use harness::{
    FIXTURE_READINESS_TIMEOUT, FailureWindow, LIBRARY, PROXIED_CALL_MAX, PROXIED_ENGINE_CALL_MAX,
    StopOnDrop, TestResult, arguments, await_workspace_ready, laid_out_workspace, proxied_call,
    proxied_engine_call, proxied_result, proxy_client, proxy_client_with, record_phase,
    relayed_proxy_client, require_success, resource_json, run_rift, rust_engine_workspace,
    tool_failure, within, workspace,
};
use rift_mcp::{
    BuildCheckout, ElectionGuard, PRESENCE_POLL_INTERVAL, START_POLL_ATTEMPT_COUNT, START_WAIT_MAX,
    ServerPresence, claim, probe,
};
use rift_protocol::configuration::WorkspaceConfiguration;
use rift_protocol::error as wire;
use rift_protocol::error::{ErrorCode, RetryDirective};
use rift_protocol::lock::{
    ProductIdentity, SERVER_LOCK_FILE_NAME, SERVER_PORT_MAX, SERVER_PORT_MIN, SERVER_TOKEN_LENGTH,
    ServerLock,
};
use rift_protocol::retry::RetryPolicy;
use rmcp::model::{CallToolRequestParams, CallToolResult, Tool};
use serde_json::json;
use surface_corpus::SurfaceFixture;
use tokio::sync::Notify;

/// The tools the workspace server advertises, in served order.
const SERVED_TOOL_NAMES: [&str; 7] = [
    "change", "edges", "feedback", "flows", "search", "sources", "symbols",
];

#[test]
fn proxied_engine_bound_covers_two_retry_sequences_and_election() {
    let retry = RetryPolicy {
        attempts: rust_engine::RUST_ENGINE_RETRY_ATTEMPTS,
        ..RetryPolicy::default()
    };
    let retry_wait: Duration = (1..retry.attempts)
        .filter_map(|attempt| retry.delay_after(attempt))
        .sum();
    let required = retry_wait * 2 + START_WAIT_MAX;
    assert!(PROXIED_ENGINE_CALL_MAX >= Duration::from_secs(120));
    assert!(PROXIED_ENGINE_CALL_MAX > required);
}

/// A fixture's `rift.toml`, accepted the way the served configuration is, gives the
/// proxy a forward budget that ends inside [`PROXIED_CALL_MAX`]: a server that stops
/// answering is refused by the proxy, naming that budget, before the case gives up on
/// the call and long before nextest ends the case.
#[test]
fn proxied_forward_budget_ends_inside_the_call_bound() -> TestResult {
    let directory = workspace()?;
    let document = fs::read_to_string(directory.path().join("rift.toml"))?;
    let environment = rift_core::acceptance::ConfigurationEnvironment::default();
    let accepted = rift_core::acceptance::accept_configuration::<WorkspaceConfiguration>(
        Some(&document),
        &environment,
    )?;
    let server = &accepted.configuration().server;
    assert_eq!(server.timeouts.index, FIXTURE_READINESS_TIMEOUT);
    let budget = rift_mcp::forward_budget(server, "search");
    assert_eq!(budget, Duration::from_secs(35));
    assert_eq!(
        rift_mcp::forward_budget(server, "symbols"),
        Duration::from_millis(26_500)
    );
    assert!(
        budget < PROXIED_CALL_MAX,
        "the proxy's forward budget must end inside the harness bound on one call: \
         forward_budget={budget:?}, PROXIED_CALL_MAX={PROXIED_CALL_MAX:?}"
    );
    Ok(())
}

/// The identity the `rift` binary under test publishes. The package's build script hands
/// this suite the same checkout it hands the binary, and a dirty build reads the binary's
/// own metadata.
fn rift_binary_identity() -> TestResult<ProductIdentity> {
    let checkout = BuildCheckout::recorded(env!("RIFT_BUILD_COMMIT"), env!("RIFT_BUILD_DIRTY"));
    Ok(rift_mcp::product_identity_of(
        checkout,
        &harness::rift_binary(),
    )?)
}

/// Poll attempts while waiting on a server to disappear: 10 seconds at
/// [`PRESENCE_POLL_INTERVAL`].
const GONE_POLL_ATTEMPT_COUNT: u32 = 100;

fn document_path(root: &Path) -> PathBuf {
    root.join(".rift").join(SERVER_LOCK_FILE_NAME)
}

fn serving_document(root: &Path) -> Option<ServerLock> {
    match probe(root) {
        ServerPresence::Serving(lock) => Some(*lock),
        ServerPresence::Starting | ServerPresence::Stale(_) | ServerPresence::Absent => None,
    }
}

/// Polls `condition` every [`PRESENCE_POLL_INTERVAL`] up to `attempts`
/// times, and for no longer than those attempts span at that interval.
///
/// A condition that probes the workspace is not instant: a probe of a port
/// nothing accepts on spends its whole connect timeout, which on Windows is
/// every refused port, so counting alone would stretch the wait several times
/// over.
async fn wait_for<T>(
    attempts: u32,
    what: &str,
    mut condition: impl FnMut() -> TestResult<Option<T>>,
) -> TestResult<T> {
    let deadline = tokio::time::Instant::now() + PRESENCE_POLL_INTERVAL.saturating_mul(attempts);
    for _ in 0..attempts {
        if let Some(value) = condition()? {
            return Ok(value);
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
    }
    Err(format!("timed out waiting for {what}").into())
}

fn ranked_symbol(name: &str) -> TestResult<serde_json::Value> {
    let parameters = serde_json::from_value(json!({"query":name,"target":"symbol"}))?;
    Ok(serde_json::to_value(workspace_client::query::tool_params(
        &workspace_client::query::retrieval(&parameters)?,
    )?)?)
}

/// Reads the fixture's `beacon` symbol from the settled ranking.
async fn beacon_lookup(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
) -> TestResult<serde_json::Value> {
    await_workspace_ready(client).await?;
    proxied_call(client, "search", &ranked_symbol("beacon")?).await
}

fn assert_beacon(lookup: &serde_json::Value) {
    let rows = workspace_client::query::rows(lookup).expect("beacon query returns bindings");
    assert_eq!(rows.len(), 1, "{lookup}");
    assert_eq!(
        workspace_client::query::literal(&rows[0], "name").expect("beacon name"),
        "beacon"
    );
}

/// Retains only the foreground child this fixture started.
struct RepositoryForeground(Child);

impl Drop for RepositoryForeground {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fixture_git(root: &Path, arguments: &[&str]) -> TestResult {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Rift fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@rift.test")
        .env("GIT_COMMITTER_NAME", "Rift fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@rift.test")
        .output()?;
    require_success(&output, "repository fixture Git command")
}

async fn repository_foreground(
    root: &Path,
    state_directory: &Path,
) -> TestResult<(RepositoryForeground, ServerLock)> {
    let mut command = Command::new(harness::rift_binary());
    let mut child = RepositoryForeground(
        harness::with_child_log_variables(&mut command)
            .args(["server", "start", "--foreground"])
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    // The relay thread copies the stream onto the test's stderr, as the inherited stream
    // did, and into the window's copy, until the stream closes; nothing joins it.
    drop(harness::relayed_child_stderr(
        &mut child.0,
        "rift server start --foreground",
    )?);
    let pid = child.0.id();
    let serving = wait_for_repository_startup(
        GONE_POLL_ATTEMPT_COUNT,
        || {
            if let Some(status) = child.0.try_wait()? {
                harness::record_exit(pid, status);
                return Err(
                    format!("repository foreground exited before serving: {status}").into(),
                );
            }
            Ok(())
        },
        || match rift_mcp::probe_state_directory(state_directory) {
            ServerPresence::Serving(lock) if lock.pid == pid => Some(*lock),
            _ => None,
        },
    )
    .await?;
    Ok((child, serving))
}

async fn wait_for_repository_startup(
    attempts: u32,
    mut require_running: impl FnMut() -> TestResult,
    mut serving: impl FnMut() -> Option<ServerLock>,
) -> TestResult<ServerLock> {
    let result = wait_for(attempts, "repository foreground startup", || {
        require_running()?;
        Ok(serving())
    })
    .await;
    if result.is_err() {
        require_running()?;
    }
    result
}

#[tokio::test(start_paused = true)]
async fn repository_foreground_checks_exit_after_the_last_sleep() -> TestResult {
    let exit = tokio::time::Instant::now() + PRESENCE_POLL_INTERVAL / 2;
    let Err(error) = wait_for_repository_startup(
        1,
        || {
            if tokio::time::Instant::now() >= exit {
                Err("repository foreground exited before serving".into())
            } else {
                Ok(())
            }
        },
        || None,
    )
    .await
    else {
        return Err("the fixture must not serve".into());
    };
    assert_eq!(
        error.to_string(),
        "repository foreground exited before serving"
    );
    Ok(())
}

#[tokio::test]
async fn repository_foreground_reports_an_exit_before_serving() -> TestResult {
    let directory = laid_out_workspace(&[("lib.rs", LIBRARY)], &harness::assigned_port_key()?)?;
    let root = directory.path();
    fixture_git(root, &["init", "--quiet"])?;
    fs::write(root.join("rift.toml"), "[server\n")?;
    let state_directory = rift_mcp::repository::serving_state_directory(root);
    let Err(error) = repository_foreground(root, &state_directory).await else {
        return Err("server started with malformed settings".into());
    };
    let error = error.to_string();
    assert!(
        error.starts_with("repository foreground exited before serving: ")
            && error.ends_with(": 1"),
        "{error}"
    );
    Ok(())
}

async fn stop_repository_foreground(root: &Path, child: &mut RepositoryForeground) -> TestResult {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let stopped = tokio::time::timeout_at(deadline, run_rift(root, &["server", "stop"])).await??;
    require_success(&stopped, "repository foreground stop")?;
    loop {
        if let Some(status) = child.0.try_wait()? {
            harness::record_exit(child.0.id(), status);
            assert!(
                status.success(),
                "repository foreground exits cleanly: {status:?}"
            );
            return Ok(());
        }
        tokio::time::timeout_at(deadline, tokio::time::sleep(PRESENCE_POLL_INTERVAL)).await?;
    }
}

async fn stop_repository_clients(
    root: &Path,
    child: &mut RepositoryForeground,
    clients: Vec<rmcp::service::RunningService<rmcp::service::RoleClient, ()>>,
) -> TestResult {
    for client in clients {
        client.cancel().await?;
    }
    stop_repository_foreground(root, child).await
}

async fn repository_workspace_reads(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    name: &str,
    names: &[&str],
) -> TestResult<String> {
    await_workspace_ready(client).await?;
    let map = within(
        "map resource",
        client.read_resource(rmcp::model::ReadResourceRequestParams::new("rift://map")),
    )
    .await??;
    let map = resource_json(&map, "rift://map")?;
    let revision = map["revision"]
        .as_str()
        .ok_or("map carries its revision")?
        .to_owned();
    let lookup = proxied_call(client, "search", &ranked_symbol(name)?)
        .await
        .map_err(|error| format!("positive search: {error:?}"))?;
    assert_eq!(
        lookup["answer"]["bindings"][0]["name"]["value"], name,
        "{lookup}"
    );
    let other = names
        .iter()
        .find(|other| **other != name)
        .ok_or("fixture has another symbol")?;
    let absent = proxied_call(client, "search", &ranked_symbol(other)?)
        .await
        .map_err(|error| format!("negative search: {error:?}"))?;
    assert!(
        absent["answer"]["bindings"]
            .as_array()
            .ok_or("search carries results")?
            .is_empty(),
        "{absent}"
    );
    let search = proxied_call(client, "search", &ranked_symbol(name)?)
        .await
        .map_err(|error| format!("search: {error:?}"))?;
    assert!(
        search["answer"]["bindings"]
            .as_array()
            .ok_or("search carries results")?
            .iter()
            .any(|hit| hit["name"]["value"] == name),
        "{search}"
    );
    let symbol_fqdn = workspace_client::captured_seed(client, name, "lib.rs").await?;
    let request = workspace_client::symbol_source_request(
        &symbol_fqdn,
        &rift_protocol::identity::SymbolNamespace::Local,
        "lib.rs",
    )?;
    let candidates = proxied_call(client, "symbols", &request)
        .await
        .map_err(|error| format!("candidates: {error:?}"))?;
    assert_eq!(
        candidates["sources"]
            .as_array()
            .ok_or("source array")?
            .len(),
        1
    );
    let syntax = workspace_client::syntax_rows(client, &symbol_fqdn, None).await?;
    assert!(
        syntax
            .iter()
            .any(|row| workspace_client::query::literal(row, "source")
                .is_ok_and(|source| source.contains(name))),
        "{syntax:?}"
    );
    Ok(revision)
}

/// Counts election refusals once the owner's drain has published records.
async fn repository_refusals(root: &Path) -> TestResult<usize> {
    const LOG_READ_RETRIES: usize = 20;
    let flush =
        Duration::from_millis(2 * rift_protocol::configuration::LOGS_FLUSH_INTERVAL_MS_DEFAULT);
    for read in 0..=LOG_READ_RETRIES {
        let logs = within(
            "repository logs",
            run_rift(root, &["server", "logs", "--json"]),
        )
        .await??;
        require_success(&logs, "repository logs")?;
        let records = String::from_utf8(logs.stdout)?;
        if !records.is_empty() {
            let mut refusals = 0;
            for line in records.lines() {
                let record: serde_json::Value = serde_json::from_str(line)?;
                if record["message"] == "workspace election refused" {
                    refusals += 1;
                }
            }
            return Ok(refusals);
        }
        if read < LOG_READ_RETRIES {
            tokio::time::sleep(flush).await;
        }
    }
    Err("the owner's log drain did not publish records".into())
}

/// Inspect the stores only once the foreground process joined both drains.
async fn check_build_logs(root: &Path, revision: &str, owner: bool) -> TestResult {
    let logs = run_rift(root, &["server", "logs", "--tail", "all", "--json"]).await?;
    require_success(&logs, "workspace build logs")?;
    let records = std::str::from_utf8(&logs.stdout)?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let assembled = records.iter().any(|record| {
        record["message"] == "assembling workspace"
            && record["fields"]["root_span"]["fields"]["workspace"]
                .as_str()
                .is_some_and(|path| Path::new(path).ends_with("worktree-é-quartz"))
    });
    assert_eq!(assembled, owner, "linked assembly in {}", root.display());
    for message in ["lexical commit settled", "dependency context published"] {
        let found = records.iter().any(|record| {
            record["message"] == message && record["fields"]["tree_revision"] == revision
        });
        assert_eq!(
            found,
            owner,
            "{message} for {revision} in {}",
            root.display()
        );
    }
    assert!(
        records
            .iter()
            .any(|record| record["message"] == "index snapshot published")
    );
    Ok(())
}

#[tokio::test]
async fn a_linked_build_reaches_only_its_own_workspace_log() -> TestResult {
    let names = ["amber", "quartz"];
    let main = laid_out_workspace(
        &[
            ("lib.rs", "pub fn amber() {}\n"),
            (
                "Cargo.toml",
                "[package]\nname='fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            ),
        ],
        &harness::assigned_port_key()?,
    )?;
    let (_parent, roots) = repository_linked_workspaces(main.path(), &names)?;
    let state = rift_mcp::repository::serving_state_directory(main.path());
    let (mut child, _) = repository_foreground(main.path(), &state).await?;
    let (first, main_revision) = Box::pin(repository_workspace_facts(&roots[0], names[0], &names))
        .await?
        .ok_or("main workspace")?;
    let (second, linked_revision) =
        Box::pin(repository_workspace_facts(&roots[1], names[1], &names))
            .await?
            .ok_or("linked workspace")?;
    assert_ne!(main_revision, linked_revision);
    stop_repository_clients(main.path(), &mut child, vec![first, second]).await?;
    check_build_logs(&roots[1], &linked_revision, true).await?;
    check_build_logs(&roots[0], &linked_revision, false).await
}

async fn a_competing_foreground_start_preserves_repository_logs(root: &Path) -> TestResult {
    let before = repository_refusals(root).await?;
    let refused = within(
        "competing foreground start",
        run_rift(root, &["server", "start", "--foreground"]),
    )
    .await??;
    assert!(
        !refused.status.success(),
        "a repository owns this workspace"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("server_already_serving"),
        "{}",
        harness::bounded_tail(&stderr)
    );
    assert!(
        stderr.contains("workspace election refused"),
        "the contender emitted the record checked against the owner's logs: {}",
        harness::bounded_tail(&stderr)
    );
    assert_eq!(
        before,
        repository_refusals(root).await?,
        "a refused process cannot write its election refusal into the owner's database"
    );
    Ok(())
}

async fn repository_workspace_facts(
    root: &Path,
    name: &str,
    names: &[&str],
) -> TestResult<
    Option<(
        rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
        String,
    )>,
> {
    let workspace = format!("workspace {name} at {}", root.display());
    let client = proxy_client(root)
        .await
        .map_err(|error| format!("{workspace} proxy startup: {error:?}"))?;
    let revision = match Box::pin(harness::in_worktree(
        root,
        repository_workspace_reads(&client, name, names),
    ))
    .await
    {
        Ok(revision) => revision,
        Err(error) if windows_indigo_first_index_failure(cfg!(windows), name, error.as_ref()) => {
            // XFAIL: https://github.com/volarized/rift/issues/530
            // Only the recorded Windows indigo initial-map refusal is expected.
            eprintln!("XFAIL https://github.com/volarized/rift/issues/530: {workspace}: {error:?}");
            client.cancel().await?;
            return Ok(None);
        }
        Err(error) => return Err(format!("{workspace} read: {error:?}").into()),
    };
    assert!(claim(root).is_err(), "repository owns this workspace store");
    assert!(
        !document_path(root).exists(),
        "workspace has no separate serving document"
    );
    Ok(Some((client, revision)))
}

/// The refusal of a client beside a server that holds the election without a document.
const UNPUBLISHED_HOLDER: &str = "a rift process holds this project, but 30s passed without a \
    readable server.json, the file that says how to reach its server: the process is still \
    starting or indexing, or the file was deleted; try again after a short delay; if this \
    repeats and no `rift index sync` is running, run `rift server stop` in the project folder, \
    and the next request starts a new server";

fn windows_indigo_first_index_failure(
    windows: bool,
    name: &str,
    error: &(dyn std::error::Error + 'static),
) -> bool {
    let Some(rmcp::ServiceError::McpError(error)) = error.downcast_ref::<rmcp::ServiceError>()
    else {
        return false;
    };
    let message = UNPUBLISHED_HOLDER;
    windows
        && name == "indigo"
        && error.code == rmcp::model::ErrorCode::INTERNAL_ERROR
        && error.message == message
        && error.data.as_ref()
            == Some(&json!({
                "code": "temporarily_unavailable",
                "message": message,
                "retry": "same_request",
                "phase": "read"
            }))
}

#[test]
fn windows_indigo_first_index_xfail_matches_only_the_recorded_refusal() {
    let message = UNPUBLISHED_HOLDER;
    let refusal = rmcp::model::ErrorData::new(
        rmcp::model::ErrorCode::INTERNAL_ERROR,
        message,
        Some(json!({
            "code": "temporarily_unavailable",
            "message": message,
            "retry": "same_request",
            "phase": "read"
        })),
    );
    let error = rmcp::ServiceError::McpError(refusal.clone());
    assert!(windows_indigo_first_index_failure(true, "indigo", &error));
    assert!(!windows_indigo_first_index_failure(false, "indigo", &error));
    assert!(!windows_indigo_first_index_failure(true, "cedar", &error));
    assert!(!windows_indigo_first_index_failure(
        true,
        "indigo",
        &rmcp::ServiceError::TransportClosed
    ));
    assert!(!windows_indigo_first_index_failure(
        true,
        "indigo",
        &std::io::Error::other(message)
    ));
    for field in ["code", "message", "retry", "phase"] {
        for replacement in [Some(json!("different refusal")), None] {
            let mut changed = refusal.clone();
            let data = changed
                .data
                .as_mut()
                .and_then(serde_json::Value::as_object_mut)
                .expect("the recorded refusal has object data");
            if let Some(value) = replacement {
                data.insert(field.to_owned(), value);
            } else {
                data.remove(field);
            }
            assert!(!windows_indigo_first_index_failure(
                true,
                "indigo",
                &rmcp::ServiceError::McpError(changed)
            ));
        }
    }
    let mut wrong_code = refusal.clone();
    wrong_code.code = rmcp::model::ErrorCode::INVALID_PARAMS;
    let mut wrong_message = refusal.clone();
    wrong_message.message = "a different readiness deadline expired".into();
    let mut missing_data = refusal;
    missing_data.data = None;
    for changed in [wrong_code, wrong_message, missing_data] {
        assert!(!windows_indigo_first_index_failure(
            true,
            "indigo",
            &rmcp::ServiceError::McpError(changed)
        ));
    }
}

fn repository_linked_workspaces(
    main: &Path,
    names: &[&str],
) -> TestResult<(tempfile::TempDir, Vec<PathBuf>)> {
    fixture_git(main, &["init", "-q"])?;
    fixture_git(main, &["add", "lib.rs", "rift.toml", "Cargo.toml"])?;
    fixture_git(
        main,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "add workspace sources",
        ],
    )?;
    let linked_parent = tempfile::tempdir()?;
    let mut roots = vec![main.to_path_buf()];
    for name in names.iter().skip(1) {
        let root = linked_parent.path().join(format!("worktree-é-{name}"));
        fixture_git(
            main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                root.to_str().ok_or("fixture path must be UTF-8")?,
                "HEAD",
            ],
        )?;
        fs::write(root.join("lib.rs"), format!("pub fn {name}() {{}}\n"))?;
        roots.push(root);
    }
    Ok((linked_parent, roots))
}

/// Source at the requested position, inside a declaration or in the unit excerpt.
/// All internal root routes share one elected process and retain separate workspace facts.
#[tokio::test]
async fn repository_foreground_routes_four_linked_workspaces_and_restarts_changed_settings()
-> TestResult {
    let names = ["amber", "cedar", "indigo", "quartz"];
    let main = laid_out_workspace(
        &[
            ("lib.rs", "pub fn amber() {}\n"),
            (
                "Cargo.toml",
                "[package]\nname='fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            ),
        ],
        &harness::assigned_port_key()?,
    )?;
    let (_linked_parent, roots) = repository_linked_workspaces(main.path(), &names)?;
    let state_directory = rift_mcp::repository::serving_state_directory(main.path());
    // Each workspace keeps its own store, so the window reads all four. The expected
    // failure of #530 returns without `passed`, so its window prints too: the proxy's
    // `start window closed without a server that answers` record, relayed above it, names
    // the last repository miss, and the stores show what the repository server reached.
    let failure_window =
        FailureWindow::begin_over(&roots.iter().map(PathBuf::as_path).collect::<Vec<_>>());
    match four_linked_workspace_checks(main.path(), &roots, names, &state_directory).await {
        Ok(true) => failure_window.passed(),
        Ok(false) => {}
        Err(error) => {
            eprintln!("test error: {error}");
            return Err(error);
        }
    }
    Ok(())
}

async fn four_linked_workspace_checks(
    main: &Path,
    roots: &[PathBuf],
    names: [&str; 4],
    state_directory: &Path,
) -> TestResult<bool> {
    // The linked workspace starts first; authority still comes from the main worktree.
    let (mut child, before) = repository_foreground(&roots[3], state_directory).await?;
    let mut clients: Vec<rmcp::service::RunningService<rmcp::service::RoleClient, ()>> = Vec::new();
    let mut revisions = std::collections::BTreeSet::new();
    for (root, name) in roots.iter().zip(names) {
        let Some((client, revision)) =
            Box::pin(repository_workspace_facts(root, name, &names)).await?
        else {
            stop_repository_clients(&roots[3], &mut child, clients).await?;
            return Ok(false);
        };
        revisions.insert(revision);
        clients.push(client);
    }
    a_competing_foreground_start_preserves_repository_logs(&roots[0]).await?;
    assert_eq!(revisions.len(), 4, "map revisions follow workspace bytes");
    let after = match rift_mcp::probe_state_directory(state_directory) {
        ServerPresence::Serving(lock) => *lock,
        other => return Err(format!("repository must remain serving: {other:?}").into()),
    };
    assert_eq!(
        before.pid, after.pid,
        "all proxies adopt one repository process"
    );
    let changed = fs::read_to_string(main.join("rift.toml"))?
        .replace("[server]\n", "[server]\nworkspaces = 5\n");
    fs::write(main.join("rift.toml"), &changed)?;
    harness::record_phase("search after authority settings change");
    let pinned = harness::in_worktree(
        &roots[3],
        proxied_call(&clients[3], "search", &ranked_symbol("quartz")?),
    )
    .await
    .map_err(|error| format!("workspace quartz after settings change search: {error:?}"))?;
    assert_eq!(
        pinned["answer"]["bindings"][0]["name"]["value"], "quartz",
        "{pinned}"
    );
    harness::record_phase("status after authority settings change");
    require_success(
        &run_rift(&roots[3], &["server", "status"]).await?,
        "status after authority settings change",
    )?;
    harness::record_phase("stopping repository clients and server");
    stop_repository_clients(&roots[3], &mut child, clients).await?;
    harness::record_phase("checking released workspace stores");
    for root in roots {
        assert!(
            claim(root).is_ok(),
            "stopped process releases workspace store"
        );
        fs::write(root.join("rift.toml"), &changed)?;
    }
    harness::record_phase("opening repository with changed settings");
    let (mut reopened, serving) = repository_foreground(&roots[1], state_directory).await?;
    assert_eq!(serving.server.workspaces, 5);
    stop_repository_foreground(&roots[1], &mut reopened).await?;
    Ok(true)
}

/// A loopback port inside the serving range that currently refuses
/// connections: provably bindable a moment ago, then released.
fn refusing_port_in_range() -> TestResult<u16> {
    for port in (SERVER_PORT_MIN..=SERVER_PORT_MAX).rev() {
        if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return Ok(port);
        }
    }
    Err("no free port in the serving range".into())
}

/// A loopback port inside the serving range, bound and held open so a
/// server pinned to it exactly fails to bind.
fn held_port_in_range() -> TestResult<TcpListener> {
    for port in SERVER_PORT_MIN..=SERVER_PORT_MAX {
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            return Ok(listener);
        }
    }
    Err("no free port in the serving range".into())
}

#[tokio::test]
async fn warm_start_adopts_the_running_server() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let started = run_rift(root, &["server", "start"]).await?;
    require_success(&started, "server start before the proxy")?;
    let before = serving_document(root).ok_or("the started server must serve")?;

    let client = proxy_client(root).await?;
    assert_beacon(&beacon_lookup(&client).await?);
    let after = serving_document(root).ok_or("the server must stay serving")?;
    assert_eq!(
        after.pid, before.pid,
        "the proxy must adopt the running server, not replace it"
    );
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn proxied_tools_list_refuses_unknown_cursor() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let client = proxy_client(root).await?;
    let page = rmcp::model::PaginatedRequestParams::default().with_cursor(Some("x".to_owned()));
    let refused = within("the proxy's tool listing", client.list_tools(Some(page)))
        .await?
        .expect_err("the server issued no list cursor");
    let rmcp::ServiceError::McpError(error) = refused else {
        return Err(format!("expected MCP error: {refused:?}").into());
    };
    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn concurrent_proxies_share_one_elected_server() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let (first, second) = tokio::join!(proxy_client(root), proxy_client(root));
    let (first, second) = (first?, second?);
    let (first_listing, second_listing) = tokio::join!(
        within("the first proxy's tool listing", first.list_tools(None)),
        within("the second proxy's tool listing", second.list_tools(None)),
    );
    for listing in [first_listing??, second_listing??] {
        assert_eq!(
            listing
                .tools
                .iter()
                .map(|tool| tool.name.as_ref())
                .collect::<Vec<_>>(),
            SERVED_TOOL_NAMES
        );
    }

    let serving = serving_document(root).ok_or("one elected server must serve both")?;
    first.cancel().await?;
    second.cancel().await?;
    let survivor = serving_document(root).ok_or("the shared server must outlive both")?;
    assert_eq!(
        survivor.pid, serving.pid,
        "exactly one server pid throughout"
    );
    failure_window.passed();
    Ok(())
}

/// The beacon lookup's whole result, once the fixture workspace answers reads.
///
/// Readiness comes from the JSON map through either tool output selection.
async fn beacon_result(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
) -> TestResult<CallToolResult> {
    await_workspace_ready(client).await?;
    proxied_result(client, "search", &ranked_symbol("beacon")?).await
}

/// Every tool one proxy lists, within the proxied-call bound.
async fn listed_tools(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
) -> TestResult<Vec<Tool>> {
    Ok(within("a tool listing", client.list_all_tools()).await??)
}

/// Content that is one non-empty text block; its wording is not asserted.
fn assert_one_text_block(result: &CallToolResult) {
    let [block] = result.content.as_slice() else {
        panic!("content must be one block, got {:?}", result.content);
    };
    let text = block.as_text().map(|text| text.text.as_str());
    assert!(
        text.is_some_and(|text| !text.is_empty()),
        "the block must be non-empty text, got {block:?}"
    );
}

fn assert_text_shape(tools: &[Tool], result: &CallToolResult) {
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect::<Vec<_>>(),
        SERVED_TOOL_NAMES
    );
    assert!(
        tools.iter().all(|tool| tool.output_schema.is_none()),
        "a text proxy must list no output schema: {tools:?}"
    );
    assert_one_text_block(result);
    assert_eq!(result.structured_content, None, "{result:?}");
}

fn assert_all_shape(tools: &[Tool], result: &CallToolResult) {
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect::<Vec<_>>(),
        SERVED_TOOL_NAMES
    );
    assert!(
        tools.iter().all(|tool| tool.output_schema.is_some()),
        "an all proxy must list the output schema of every tool: {tools:?}"
    );
    assert_one_text_block(result);
    assert_beacon(
        result
            .structured_content
            .as_ref()
            .expect("an all proxy must return structured content"),
    );
}

#[tokio::test]
async fn text_output_proxy_lists_no_output_schema_and_returns_no_structured_content() -> TestResult
{
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let client = proxy_client_with(root, &["--output=text"]).await?;
    let tools = listed_tools(&client).await?;
    let result = beacon_result(&client).await?;
    assert_text_shape(&tools, &result);
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn default_proxy_lists_no_output_schemas_and_returns_text() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let client = proxy_client_with(root, &[]).await?;
    let tools = listed_tools(&client).await?;
    let result = beacon_result(&client).await?;
    assert_text_shape(&tools, &result);
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// A text proxy returns only the compact map.
#[tokio::test]
async fn text_output_proxy_returns_the_map_as_compact_text() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let client = proxy_client_with(root, &["--output=text"]).await?;
    await_workspace_ready(&client).await?;
    let answer = within(
        "map resource",
        client.read_resource(rmcp::model::ReadResourceRequestParams::new("rift://map")),
    )
    .await??;
    assert_eq!(answer.contents.len(), 1, "{:?}", answer.contents);
    let compact = workspace_client::resource_text(&answer, "rift://map")?;
    assert!(compact.starts_with("workspace map\n"), "{compact}");
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// A text proxy returns only the compact map.
#[tokio::test]
async fn default_proxy_returns_the_map_as_compact_text() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let client = proxy_client_with(root, &[]).await?;
    await_workspace_ready(&client).await?;
    let answer = within(
        "map resource",
        client.read_resource(rmcp::model::ReadResourceRequestParams::new("rift://map")),
    )
    .await??;
    assert_eq!(answer.contents.len(), 1, "{:?}", answer.contents);
    let compact = workspace_client::resource_text(&answer, "rift://map")?;
    assert!(compact.starts_with("workspace map\n"), "{compact}");
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn all_and_text_proxies_share_one_server_and_keep_their_own_shape() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let (all, text) = tokio::join!(
        proxy_client_with(root, &["--output", "all"]),
        proxy_client_with(root, &["--output", "text"]),
    );
    let (all, text) = (all?, text?);
    let (all_tools, text_tools) = (listed_tools(&all).await?, listed_tools(&text).await?);
    await_workspace_ready(&all).await?;
    proxied_call(&all, "search", &ranked_symbol("beacon")?).await?;
    let (all_result, text_result) = tokio::join!(beacon_result(&all), beacon_result(&text));
    let (all_result, text_result) = (all_result?, text_result?);
    assert_all_shape(&all_tools, &all_result);
    assert_text_shape(&text_tools, &text_result);
    let (all_map, text_map) = Box::pin(within("map resource", async {
        tokio::join!(
            all.read_resource(rmcp::model::ReadResourceRequestParams::new("rift://map")),
            text.read_resource(rmcp::model::ReadResourceRequestParams::new("rift://map")),
        )
    }))
    .await?;
    let (all_map, text_map) = (all_map?, text_map?);
    assert_eq!(all_map.contents.len(), 2, "{:?}", all_map.contents);
    assert_eq!(text_map.contents.len(), 1, "{:?}", text_map.contents);
    assert_eq!(
        workspace_client::resource_text(&all_map, "rift://map")?,
        workspace_client::resource_text(&text_map, "rift://map")?,
    );
    assert!(resource_json(&all_map, "rift://map")?["revision"].is_string());

    let serving = serving_document(root).ok_or("one elected server must serve both")?;
    all.cancel().await?;
    text.cancel().await?;
    let survivor = serving_document(root).ok_or("the shared server must outlive both")?;
    assert_eq!(
        survivor.pid, serving.pid,
        "exactly one server pid throughout"
    );
    failure_window.passed();
    Ok(())
}

/// Most polls of a search before the lexical population pass has landed.
const SEARCH_POPULATION_POLLS_MAX: usize = 60;

/// Reads the fixture's selected commits after the shared history readiness gate.
async fn await_commit_population(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> TestResult {
    let request = json!({"query":"SELECT ?hit { SERVICE :search { ?hit :target 'commit'; :query 'witness' } }"});
    let answer = proxied_call(client, "search", &request).await?;
    if answer["answer"]["bindings"]
        .as_array()
        .is_some_and(|hits| !hits.is_empty())
    {
        Ok(())
    } else {
        Err(format!("the history store did not answer commit search: {answer}").into())
    }
}

/// The text of a result that is one text block.
fn text_of(result: &CallToolResult) -> TestResult<&str> {
    let [block] = result.content.as_slice() else {
        return Err(format!("content must be one block, got {:?}", result.content).into());
    };
    Ok(block
        .as_text()
        .ok_or("the block must be text")?
        .text
        .as_str())
}

/// Checks the one generated blank node alongside every fixed term in the fixture.
fn assert_term_kind_text(text: &str) -> TestResult {
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("row 1 | page 1/1"));
    assert_eq!(lines.next(), Some("context: worktree=. (main worktree)"));
    assert_eq!(lines.next(), Some(""));
    assert!(
        lines
            .next()
            .is_some_and(|line| line.starts_with("| ?blank "))
    );
    assert!(lines.next().is_some_and(|line| line.starts_with("| ---")));
    let row = lines.next().ok_or("term-kind row missing")?;
    let cells: Vec<_> = row.trim_matches('|').split('|').map(str::trim).collect();
    let [blank, iri, number, language] = cells.as_slice() else {
        return Err("term-kind row needs four columns".into());
    };
    assert!(
        blank
            .strip_prefix("_:")
            .is_some_and(|value| !value.is_empty())
    );
    assert_eq!(*iri, "<urn:fixture:term>");
    assert_eq!(*number, "1");
    assert_eq!(*language, r#""hello"@en"#);
    assert!(lines.next().is_none());
    Ok(())
}

fn assert_proxy_result_forms(
    name: &str,
    all_result: &rmcp::model::CallToolResult,
    text_result: &rmcp::model::CallToolResult,
) {
    assert_ne!(all_result.is_error, Some(true), "{name}: {all_result:?}");
    assert_ne!(text_result.is_error, Some(true), "{name}: {text_result:?}");
    assert_eq!(
        text_result.structured_content, None,
        "{name}: {text_result:?}"
    );
}

/// How many parts the `search` requests of the surface corpus are compared in.
const SEARCH_PARTS: usize = 3;

/// The requests of the surface corpus one test compares; the parts together hold each
/// request once.
#[derive(Clone, Copy, Debug)]
enum CorpusPart {
    /// Every `search` request whose position among them leaves this remainder by
    /// [`SEARCH_PARTS`].
    Search(usize),
    /// The requests of the other tools.
    OtherTools,
}

impl CorpusPart {
    fn of(
        self,
        corpus: Vec<(&'static str, serde_json::Value)>,
    ) -> Vec<(&'static str, serde_json::Value)> {
        let (searches, others): (Vec<_>, Vec<_>) =
            corpus.into_iter().partition(|(tool, _)| *tool == "search");
        match self {
            Self::Search(part) => searches
                .into_iter()
                .skip(part)
                .step_by(SEARCH_PARTS)
                .collect(),
            Self::OtherTools => others,
        }
    }
}

/// The `all` and `text` proxies write the same compact answer. Each continuation from
/// an independently evaluated query can be replayed through the proxy that returned it.
///
/// The text-against-structured checks of `rift-mcp` (`crates/rift-mcp/tests/text_complete`) live
/// in that crate's test binary and are not shared here: they run over the whole surface corpus
/// there.
///
/// One test compares one part of the corpus against a server of its own, so no test sends
/// every request.
async fn assert_both_proxies_write_the_same_text(part: CorpusPart) -> TestResult {
    let fixture = SurfaceFixture::start_with_configuration(Ok).await?;
    let root = fixture.root();
    let cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let (all, text) = tokio::join!(
        proxy_client_with(root, &["--output", "all"]),
        proxy_client_with(root, &["--output", "text"]),
    );
    let (all, text) = (all?, text?);
    await_surface_population(&all).await?;

    let requests = part.of(surface_corpus::prepared_corpus(&all).await?);
    assert!(!requests.is_empty(), "{part:?} holds requests");
    'cases: for (name, initial_request) in requests {
        let mut request = initial_request;
        loop {
            if name == "search"
                && let Err(error) = proxied_call(&all, "search", &request).await
            {
                // XFAIL: https://github.com/volarized/rift/issues/583
                // Only this traversal refusal with the recorded upstream panic is expected.
                let message = error.to_string();
                if request["query"]
                    .as_str()
                    .is_some_and(|query| query.contains(":calls") || query.contains(":references"))
                    && message.contains("the embedded ty engine panicked while it answered")
                    && message.contains("rift.lsp.engine_refused_terminal")
                {
                    // The CLI reads persisted records directly; the drain may still hold
                    // the just-produced panic record until its flush interval ends.
                    within("upstream span panic record", async {
                        loop {
                            let logs =
                                run_rift(root, &["server", "logs", "--level", "error"]).await?;
                            require_success(&logs, "upstream span panic record")?;
                            let records = String::from_utf8_lossy(&logs.stdout);
                            if records
                                .replace('\\', "/")
                                .contains("tracing-opentelemetry-0.34.0/src/layer.rs:1137")
                                && records.contains("payload=Span not found, this is a bug")
                            {
                                break TestResult::Ok(());
                            }
                            tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
                        }
                    })
                    .await??;
                    rift_tracing::warn!(
                        expected_failure = "https://github.com/volarized/rift/issues/583",
                        %error,
                        "XFAIL: the upstream OpenTelemetry span panic repeated past the retry table"
                    );
                    eprintln!("XFAIL https://github.com/volarized/rift/issues/583: {error}");
                    continue 'cases;
                }
                return Err(error);
            }
            let (all_result, text_result) = tokio::join!(
                proxied_result(&all, name, &request),
                proxied_result(&text, name, &request),
            );
            let (all_result, text_result) = (all_result?, text_result?);
            assert_proxy_result_forms(name, &all_result, &text_result);
            text_complete::assert_text_states(name, &all_result);
            let reference = all_result
                .structured_content
                .as_ref()
                .ok_or("all proxy must return structured content")?;
            assert_proxy_texts(&all, &text, &request, &all_result, &text_result).await?;
            let page = reference["page"].as_u64().unwrap_or(1);
            let pages = reference["pages"].as_u64().unwrap_or(0);
            if page >= pages {
                break;
            }
            request["page"] = json!(page + 1);
            if name != "search"
                && let Some(revision) = reference.get("revision")
            {
                request["revision"] = revision.clone();
            }
        }
    }

    all.cancel().await?;
    text.cancel().await?;
    record_phase("proxies stopped");
    // The window stays open over the server's stop, so a kill during it leaves the phases.
    drop(cleanup);
    record_phase("server stopped");
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn both_proxies_write_the_same_text_for_the_first_part_of_searches() -> TestResult {
    Box::pin(assert_both_proxies_write_the_same_text(CorpusPart::Search(
        0,
    )))
    .await
}

#[tokio::test]
async fn both_proxies_write_the_same_text_for_the_second_part_of_searches() -> TestResult {
    Box::pin(assert_both_proxies_write_the_same_text(CorpusPart::Search(
        1,
    )))
    .await
}

#[tokio::test]
async fn both_proxies_write_the_same_text_for_the_third_part_of_searches() -> TestResult {
    Box::pin(assert_both_proxies_write_the_same_text(CorpusPart::Search(
        2,
    )))
    .await
}

#[tokio::test]
async fn both_proxies_write_the_same_text_for_every_tool_but_search() -> TestResult {
    Box::pin(assert_both_proxies_write_the_same_text(
        CorpusPart::OtherTools,
    ))
    .await
}

async fn await_surface_population(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> TestResult {
    await_workspace_ready(client).await?;
    proxied_call(
        client,
        "search",
        &serde_json::to_value(workspace_client::query::tool_params(
            &workspace_client::query::declaration("beacon", "lib.rs"),
        )?)?,
    )
    .await?;
    await_commit_population(client).await?;
    Ok(())
}

fn is_paged_index_request(name: &str, request: &serde_json::Value) -> bool {
    name == "search"
        && request["query"]
            .as_str()
            .is_some_and(|query| query.starts_with("SELECT ?index { VALUES ?index { "))
        && surface_corpus::corpus()
            .last()
            .is_some_and(|(tool, expected)| *tool == name && expected == request)
}

/// Checks the first page and follows the continuation printed by this proxy.
async fn assert_paged_index_text(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    result: &CallToolResult,
) -> TestResult {
    let max_results = rift_protocol::read::MAX_RESULTS_DEFAULT;
    let total = max_results + 1;
    let mut expected = format!(
        "rows 1-{max_results} of {total} | page 1/2\ncontext: worktree=. (main worktree)\n\n| ?index |\n| ------ |\n"
    );
    for index in 0..max_results {
        writeln!(expected, "| {index:<6} |")?;
    }
    assert_eq!(text_of(result)?, expected);
    let query = format!(
        "SELECT ?index {{ VALUES ?index {{ {} }} }} ORDER BY ?index",
        (0..=max_results)
            .map(|index| index.to_string())
            .collect::<Vec<_>>()
            .join(" ")
    );
    let request = json!({"query":query,"page":2,"max_results":max_results});
    let held = proxied_result(client, "search", &request).await?;
    assert_ne!(held.is_error, Some(true), "{held:?}");
    assert_eq!(
        text_of(&held)?,
        format!(
            "row {total} of {total} | page 2/2\ncontext: worktree=. (main worktree)\n\n| ?index |\n| ------ |\n| {max_results:<6} |\n"
        )
    );
    Ok(())
}

async fn assert_proxy_texts(
    all: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    text: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    request: &serde_json::Value,
    all_result: &CallToolResult,
    text_result: &CallToolResult,
) -> TestResult {
    if request["query"]
        == "SELECT (BNODE() AS ?blank) (<urn:fixture:term> AS ?iri) (1 AS ?number) ('hello'@en AS ?language) WHERE {}"
    {
        assert_term_kind_text(text_of(all_result)?)?;
        assert_term_kind_text(text_of(text_result)?)?;
    } else if is_paged_index_request("search", request) {
        Box::pin(assert_paged_index_text(all, all_result)).await?;
        Box::pin(assert_paged_index_text(text, text_result)).await?;
    } else {
        assert_eq!(text_of(all_result)?, text_of(text_result)?, "{request}");
    }
    Ok(())
}

/// `page` applies to every symbol of an `edges` list: a symbol with fewer pages answers empty
/// lists with its totals, and the others answer their page.
#[tokio::test]
async fn an_edges_list_answers_a_page_that_one_symbol_does_not_have() -> TestResult {
    let directory = laid_out_workspace(
        &[
            (
                "flow.mjs",
                "export function entry() { finish(); }\nexport function again() { finish(); }\nfunction finish() {}\n",
            ),
            ("other.mjs", "export function other() {}\n"),
        ],
        "",
    )?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let client = proxy_client(root).await?;
    await_workspace_ready(&client).await?;
    workspace_client::captured_seed(&client, "entry", "flow.mjs").await?;
    workspace_client::captured_seed(&client, "other", "other.mjs").await?;
    let request = |page: u64| {
        json!({
            "symbol": [
                "rift://symbol/javascript/flow#finish",
                "rift://symbol/javascript/other#other",
            ],
            "direction": "in", "max_results": 1, "page": page,
        })
    };
    let first = proxied_call(&client, "edges", &request(1)).await?;
    let pages = |answer: &serde_json::Value, index: usize| {
        answer["symbols"][index]["pages"]
            .as_u64()
            .ok_or_else(|| format!("the answer counts its pages: {answer}"))
    };
    let (long, short) = (pages(&first, 0)?, pages(&first, 1)?);
    assert!(long > short, "{first}");
    for page in [short + 1, long + 1] {
        let answer = proxied_call(&client, "edges", &request(page)).await?;
        for (index, last) in [long, short].into_iter().enumerate() {
            let entry = &answer["symbols"][index];
            assert_eq!(entry["page"], page, "{answer}");
            assert_eq!(entry["pages"], last, "{answer}");
            let incoming = &entry["edges"]["in"];
            assert_eq!(
                incoming["total"], first["symbols"][index]["edges"]["in"]["total"],
                "{answer}"
            );
            assert_eq!(
                incoming["items"].as_array().map(Vec::len),
                Some(usize::from(page <= last)),
                "{answer}"
            );
            assert_eq!(incoming.get("first").is_some(), page <= last, "{answer}");
        }
    }
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// A failing tool call completes as an error result through both proxies: `is_error`, one
/// text block, the same text in both, and no structured content, which the `text` proxy
/// has none to strip. Invalid arguments, a missing endpoint, a source outside its symbol,
/// and an oversized flow page retain their own code and retry directive.
#[tokio::test]
async fn a_failing_tool_call_returns_the_same_error_text_through_both_proxies() -> TestResult {
    let directory = laid_out_workspace(
        &[
            (
                "flow.mjs",
                "export function entry() { finish(); }\nfunction finish() {}\n",
            ),
            ("other.mjs", "export function other() {}\n"),
        ],
        "",
    )?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let (all, text) = tokio::join!(
        proxy_client_with(root, &["--output", "all"]),
        proxy_client_with(root, &["--output", "text"]),
    );
    let (all, text) = (all?, text?);
    await_workspace_ready(&all).await?;
    workspace_client::captured_seed(&all, "entry", "flow.mjs").await?;
    workspace_client::captured_seed(&all, "other", "other.mjs").await?;
    let entry = "rift://symbol/javascript/flow#entry";
    let finish = "rift://symbol/javascript/flow#finish";
    for (tool, request, code) in [
        ("search", json!({"query": ""}), ErrorCode::InvalidRequest),
        (
            "flows",
            json!({"from": "rift://symbol/javascript/flow#entr", "to": finish}),
            ErrorCode::ResourceNotFound,
        ),
        (
            "edges",
            json!({"symbol": entry, "source": "rift://source?namespace=local&path=other.mjs"}),
            ErrorCode::InvalidRequest,
        ),
        (
            "flows",
            json!({"from": entry, "to": finish, "max_results": rift_protocol::mcp_flows::FLOWS_MAX_RESULTS + 1}),
            ErrorCode::LimitExceeded,
        ),
    ] {
        let (all_result, text_result) = tokio::join!(
            proxied_result(&all, tool, &request),
            proxied_result(&text, tool, &request),
        );
        let (all_result, text_result) = (all_result?, text_result?);

        for result in [&all_result, &text_result] {
            assert_eq!(result.is_error, Some(true), "{request}: {result:?}");
            assert!(result.structured_content.is_none(), "{request}: {result:?}");
            let failure = tool_failure(result)?;
            assert_eq!(failure.code, code, "{request}: {failure:?}");
            assert_eq!(
                failure.retry,
                RetryDirective::Never,
                "{request}: {failure:?}"
            );
            assert!(!failure.message.is_empty(), "{request}: {failure:?}");
        }
        let (all_failure, text_failure) = (tool_failure(&all_result)?, tool_failure(&text_result)?);
        assert_eq!(all_failure.text, text_failure.text, "{request}");
        assert_eq!(all_failure.message, text_failure.message, "{request}");
    }

    all.cancel().await?;
    text.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// Stops the serving server mid-session and returns its document once it has left.
async fn stop_serving_server(root: &Path) -> TestResult<ServerLock> {
    let first = serving_document(root).ok_or("the first server must serve")?;
    let stopped = run_rift(root, &["server", "stop"]).await?;
    require_success(&stopped, "server stop mid-session")?;
    wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the stopped server to leave",
        || Ok(serving_document(root).is_none().then_some(())),
    )
    .await?;
    Ok(first)
}

/// The fixture keeps the default serving range: a second server is elected in the
/// same workspace, and the range lets it bind whether or not the first server's
/// port is free yet.
#[tokio::test]
async fn proxy_session_reconnects_after_a_server_restart() -> TestResult {
    let directory = laid_out_workspace(&[("lib.rs", LIBRARY)], "")?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let client = proxy_client(root).await?;
    assert_beacon(&beacon_lookup(&client).await?);
    let first = stop_serving_server(root).await?;

    assert_beacon(&beacon_lookup(&client).await?);
    let second = serving_document(root).ok_or("the reconnect must elect a server")?;
    assert_ne!(
        second.pid, first.pid,
        "the same session must be served by a freshly elected process"
    );
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// Edits of a startup setting in `rift.toml` replace the server, once while the session is
/// silent and once more while its calls run: each call is answered.
#[tokio::test]
async fn proxy_session_answers_while_settings_edits_replace_the_server() -> TestResult {
    let directory = workspace()?;
    let root = fs::canonicalize(directory.path())?;
    fixture_git(&root, &["init", "-q"])?;
    fixture_git(&root, &["add", "lib.rs", "rift.toml"])?;
    fixture_git(
        &root,
        &["-c", "commit.gpgsign=false", "commit", "-qm", "add sources"],
    )?;
    let _cleanup = StopOnDrop::new(&root);
    let failure_window = FailureWindow::begin(&root);
    let file = root.join("rift.toml");
    let original = fs::read_to_string(&file)?;
    let edit = |workers: u32| {
        let table = format!("[server]\nlimits.cpu = {workers}\n");
        fs::write(&file, original.replacen("[server]\n", &table, 1))
    };
    let replacement = |pid: u32| move |lock: ServerLock| (lock.pid != pid).then_some(lock.pid);

    let client = proxy_client(&root).await?;
    assert_beacon(&beacon_lookup(&client).await?);
    let first = serving_document(&root).ok_or("the first server must serve")?;
    edit(5)?;
    let second = wait_for(
        START_POLL_ATTEMPT_COUNT,
        "the edit to replace the server",
        || Ok(serving_document(&root).and_then(replacement(first.pid))),
    )
    .await?;

    edit(6)?;
    let calls = async {
        loop {
            assert_beacon(&beacon_lookup(&client).await?);
            if serving_document(&root)
                .and_then(replacement(second))
                .is_some()
            {
                return TestResult::Ok(());
            }
        }
    };
    within("calls through the second replacement", calls).await??;

    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// `git init` runs in the folder of a running server. A client that starts then is answered,
/// the open one goes on, and one server of the repository serves both.
#[tokio::test]
async fn a_folder_that_becomes_a_repository_serves_new_and_open_clients() -> TestResult {
    let directory = workspace()?;
    let root = fs::canonicalize(directory.path())?;
    let _cleanup = StopOnDrop::new(&root);
    let failure_window = FailureWindow::begin(&root);
    let open = proxy_client(&root).await?;
    assert_beacon(&beacon_lookup(&open).await?);
    let first = serving_document(&root).ok_or("the folder's server must serve")?;

    fixture_git(&root, &["init", "-q"])?;
    assert_one_other_server_answers(&root, open, &first).await?;
    failure_window.passed();
    Ok(())
}

/// The opposite: the repository's `.git` goes, and the folder's own server serves both.
///
/// Windows moves no folder that holds an open file, so `.git` stays while the server runs.
#[cfg(unix)]
#[tokio::test]
async fn a_repository_without_its_git_folder_serves_new_and_open_clients() -> TestResult {
    let directory = workspace()?;
    let root = fs::canonicalize(directory.path())?;
    let aside = tempfile::tempdir()?;
    fixture_git(&root, &["init", "-q"])?;
    let _cleanup = StopOnDrop::new(&root);
    let failure_window = FailureWindow::begin(&root);
    let open = proxy_client(&root).await?;
    assert_beacon(&beacon_lookup(&open).await?);
    let first = serving_document(&root).ok_or("the repository's server must serve")?;

    fs::rename(root.join(".git"), aside.path().join("git"))?;
    assert_one_other_server_answers(&root, open, &first).await?;
    failure_window.passed();
    Ok(())
}

/// Requires that a client started now and the `open` one are answered, by one server other
/// than `first`.
async fn assert_one_other_server_answers(
    root: &Path,
    open: rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    first: &ServerLock,
) -> TestResult {
    let started = proxy_client(root).await?;
    assert_beacon(&beacon_lookup(&started).await?);
    let second = serving_document(root).ok_or("a server must serve the new client")?;
    assert_ne!(second.pid, first.pid, "the earlier server handed over");
    assert_beacon(&beacon_lookup(&open).await?);
    let last = serving_document(root).ok_or("a server must serve the open client")?;
    assert_eq!(last.pid, second.pid, "one server answers both clients");
    started.cancel().await?;
    open.cancel().await?;
    Ok(())
}

/// The same restart on a text proxy: the reconnected session keeps its output selection.
#[tokio::test]
async fn text_proxy_session_keeps_its_output_after_a_server_restart() -> TestResult {
    let directory = laid_out_workspace(&[("lib.rs", LIBRARY)], "")?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let client = proxy_client_with(root, &["--output=text"]).await?;
    let tools = listed_tools(&client).await?;
    let result = beacon_result(&client).await?;
    assert_text_shape(&tools, &result);
    let first = stop_serving_server(root).await?;

    let tools = listed_tools(&client).await?;
    let result = beacon_result(&client).await?;
    assert_text_shape(&tools, &result);
    let second = serving_document(root).ok_or("the reconnect must elect a server")?;
    assert_ne!(
        second.pid, first.pid,
        "the same session must be served by a freshly elected process"
    );
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn stale_lock_document_yields_a_fresh_election() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    fs::create_dir_all(root.join(".rift"))?;
    let stale = ServerLock {
        port: 12_345,
        token: "a".repeat(SERVER_TOKEN_LENGTH),
        pid: 1,
        identity: rift_binary_identity()?,
        server: rift_protocol::configuration::ServerConfiguration::default(),
        root: None,
        namespace: None,
    };
    fs::write(document_path(root), serde_json::to_vec(&stale)?)?;
    assert!(
        serving_document(root).is_none(),
        "a document without an election holder is not serving"
    );

    let client = proxy_client(root).await?;
    assert_beacon(&beacon_lookup(&client).await?);
    let serving = serving_document(root).ok_or("a fresh server must replace the stale lock")?;
    assert_ne!(serving.pid, 1, "the stale pid must be replaced");
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// The zero-byte file under `.rift` a server claims the election on, by
/// locking it exclusively.
const ELECTION_FILE_NAME: &str = "server.lock";

/// A claim that meets any lock on the election file loses the start election,
/// a shared one included. This test keeps a shared lock on the file the way a
/// probe's lock outlives the probe on Windows, which releases a closed handle's
/// locks lazily, so the proxy's first spawned server loses an election no
/// process holds and exits. Once the lock goes, the proxy spawns again inside
/// its start window, and the call is served.
// Startup refusal observation: https://github.com/volarized/rift/issues/490
#[tokio::test]
async fn a_start_lost_to_a_lingering_shared_lock_spawns_again() -> TestResult {
    let directory = harness::laid_out_workspace(&[("lib.rs", harness::LIBRARY)], "")?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    fs::create_dir_all(root.join(".rift"))?;
    let lingering = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(".rift").join(ELECTION_FILE_NAME))?;
    lingering.try_lock_shared()?;

    let (client, mut stderr) = relayed_proxy_client(root).await?;
    // Wait for the proxy's verdict on the first child's exit. Its log can
    // omit the child's stderr when that field is too long.
    let mut lookup = Box::pin(beacon_lookup(&client));
    tokio::select! {
        lost = stderr.wait_for("the spawned server lost the start election") => lost?,
        early = &mut lookup => {
            early?;
            return Err("the lookup succeeded while the shared lock was held".into());
        }
    }
    for name in ["index", "metrics"] {
        assert!(
            !root.join(".rift").join(name).exists(),
            "a refused child opens no database: {name}"
        );
    }
    lingering.unlock()?;
    drop(lingering);
    assert_beacon(&lookup.await?);
    serving_document(root).ok_or("a spawn after the lost election must serve")?;
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// A workspace server this test holds in place of a `rift server` of another release.
///
/// It holds the election, publishes its lock document, and answers an authorized
/// `POST /api/stop` the way a server does - `202 Accepted`, or a reset connection from
/// one already stopping - then closes its port and releases the election, so another
/// server can be elected.
struct RecordedServer {
    accepted: Arc<AtomicUsize>,
    stop: Arc<Notify>,
    served: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl RecordedServer {
    /// Holds the election, binds a port, and publishes a lock recording `version`.
    /// Answers the guard, the bound port, and the token the lock records.
    async fn published(
        root: &Path,
        version: &str,
    ) -> TestResult<(ElectionGuard, tokio::net::TcpListener, String)> {
        let guard = claim(root)?;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let token = "r".repeat(SERVER_TOKEN_LENGTH);
        let document = json!({
            "port": listener.local_addr()?.port(),
            "token": token,
            "pid": std::process::id(),
            "identity": {
                "version": version,

            },
            "server": rift_protocol::configuration::ServerConfiguration::default(),
        });
        fs::write(document_path(root), serde_json::to_vec(&document)?)?;
        Ok((guard, listener, token))
    }

    /// Starts a server whose lock records `version` and that accepts a stop request.
    async fn start(root: &Path, version: &str) -> TestResult<Self> {
        let (guard, listener, token) = Self::published(root, version).await?;
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(Notify::new());
        let expected = format!("Bearer {token}");
        let (counted, stopping) = (Arc::clone(&accepted), Arc::clone(&stop));
        let router = axum::Router::new().route(
            "/api/stop",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let (counted, stopping) = (Arc::clone(&counted), Arc::clone(&stopping));
                let authorized = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .is_some_and(|value| value.as_bytes() == expected.as_bytes());
                async move {
                    if !authorized {
                        return axum::http::StatusCode::UNAUTHORIZED;
                    }
                    counted.fetch_add(1, Ordering::SeqCst);
                    stopping.notify_one();
                    axum::http::StatusCode::ACCEPTED
                }
            }),
        );
        let shutdown = Arc::clone(&stop);
        let served = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { shutdown.notified().await })
                .await?;
            // The port closed first; the election releases with the guard, as a
            // stopping server's does.
            drop(guard);
            Ok::<(), std::io::Error>(())
        });
        Ok(Self {
            accepted,
            stop,
            served,
        })
    }

    /// Starts a server whose lock records `version` and that is already stopping when the
    /// stop request arrives: it resets that request's connection without an answer, which
    /// reaches the proxy as a transport failure, as the exit of a stopping server does on
    /// Windows. Then it closes its port and releases the election.
    async fn start_resetting_stop(root: &Path, version: &str) -> TestResult<Self> {
        let (guard, listener, token) = Self::published(root, version).await?;
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(Notify::new());
        let expected = format!("authorization: bearer {token}");
        let (counted, shutdown) = (Arc::clone(&accepted), Arc::clone(&stop));
        let served = tokio::spawn(async move {
            loop {
                let (mut stream, _) = tokio::select! {
                    () = shutdown.notified() => break,
                    connection = listener.accept() => connection?,
                };
                // A presence probe connects and sends nothing; only the stop request
                // arrives with a head.
                let mut head = vec![0_u8; 4_096];
                let read = tokio::io::AsyncReadExt::read(&mut stream, &mut head)
                    .await
                    .unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..read]).to_ascii_lowercase();
                if head.starts_with("post /api/stop") && head.contains(&expected) {
                    counted.fetch_add(1, Ordering::SeqCst);
                    stream.set_zero_linger()?;
                    break;
                }
            }
            drop(listener);
            drop(guard);
            Ok::<(), std::io::Error>(())
        });
        Ok(Self {
            accepted,
            stop,
            served,
        })
    }

    /// How many authorized stop requests the server acted on.
    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    /// Waits for the server to close its port and release the election, stopping it
    /// first when no request did.
    async fn stopped(self) -> TestResult {
        self.stop.notify_one();
        within("the recorded server to release its election", self.served).await???;
        Ok(())
    }
}

/// A proxy asks the server of an older release to stop, starts one from its own binary
/// once the election releases, and serves the request.
#[tokio::test]
async fn an_older_server_is_replaced_and_the_request_served() -> TestResult {
    let directory = laid_out_workspace(&[("lib.rs", LIBRARY)], "")?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let older = RecordedServer::start(root, "0.0.1").await?;

    let client = proxy_client(root).await?;
    assert_beacon(&beacon_lookup(&client).await?);
    assert!(
        older.accepted() >= 1,
        "the proxy asks the older server to stop"
    );
    older.stopped().await?;
    let serving = serving_document(root).ok_or("a server of this build must serve")?;
    assert_eq!(serving.identity, rift_binary_identity()?);
    assert_ne!(serving.pid, std::process::id());
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// A stop request that meets an older server already stopping fails in transport, and
/// does not decide the outcome: the proxy reads the election again, finds it released,
/// starts a server from its own binary, and serves the request.
#[tokio::test]
async fn a_stop_reset_by_a_leaving_older_server_still_ends_with_a_new_server() -> TestResult {
    let directory = laid_out_workspace(&[("lib.rs", LIBRARY)], "")?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let older = RecordedServer::start_resetting_stop(root, "0.0.1").await?;

    let client = proxy_client(root).await?;
    assert_beacon(&beacon_lookup(&client).await?);
    assert_eq!(
        older.accepted(),
        1,
        "the proxy asks the older server to stop once"
    );
    older.stopped().await?;
    let serving = serving_document(root).ok_or("a server of this build must serve")?;
    assert_eq!(serving.identity, rift_binary_identity()?);
    assert_ne!(serving.pid, std::process::id());
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// Serves a proxy against a recorded server of `version`, and requires its call to be
/// refused with both identities and the operator's next step, the server never asked to
/// stop.
async fn assert_refused_without_a_stop(version: &str) -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let recorded = RecordedServer::start(root, version).await?;

    let client = proxy_client(root).await?;
    let refusal = within(
        "the refusal from a server this proxy does not replace",
        client.call_tool(
            CallToolRequestParams::new("search").with_arguments(arguments(&serde_json::to_value(
                workspace_client::query::tool_params(&workspace_client::query::declaration(
                    "beacon", "lib.rs",
                ))?,
            )?)?),
        ),
    )
    .await?
    .expect_err("the recorded server must refuse the call");
    let rmcp::ServiceError::McpError(data) = refusal else {
        panic!("expected a protocol-level refusal, got {refusal:?}");
    };
    assert!(
        data.message
            .contains("workspace server identity differs from this rift process"),
        "{}",
        data.message
    );
    assert!(data.message.contains(version), "{}", data.message);
    assert!(
        data.message
            .contains("reconnect the MCP client (restart `rift mcp`)"),
        "{}",
        data.message
    );
    assert_eq!(recorded.accepted(), 0, "the server is never asked to stop");
    client.cancel().await?;
    recorded.stopped().await?;
    failure_window.passed();
    Ok(())
}

/// A proxy never displaces a newer server.
#[tokio::test]
async fn a_newer_server_is_refused_with_operator_guidance() -> TestResult {
    assert_refused_without_a_stop("999.0.0").await
}

/// Two development builds of one version never replace each other: a server of this
/// version from another commit is refused, as a newer one is.
#[tokio::test]
async fn another_build_of_this_version_is_refused_with_operator_guidance() -> TestResult {
    let another_build = format!(
        "{}+71ea9ed284538bd4b5429df592afd7424e2bad13",
        env!("CARGO_PKG_VERSION")
    );
    assert_refused_without_a_stop(&another_build).await
}

/// Two proxies of one build race to replace the same older server. Both may ask it to
/// stop and both may start a server, and the election keeps exactly one: each proxy
/// connects to that one server, whose pid the lock records, and both requests are
/// served by it.
#[tokio::test]
async fn two_proxies_replacing_one_older_server_end_with_one_new_server() -> TestResult {
    let directory = laid_out_workspace(&[("lib.rs", LIBRARY)], "")?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let older = RecordedServer::start(root, "0.0.1").await?;

    let (first, second) = tokio::join!(relayed_proxy_client(root), relayed_proxy_client(root));
    let ((first, first_stderr), (second, second_stderr)) = (first?, second?);
    let (first_lookup, second_lookup) = tokio::join!(beacon_lookup(&first), beacon_lookup(&second));
    assert_beacon(&first_lookup?);
    assert_beacon(&second_lookup?);
    assert!(older.accepted() >= 1, "the older server is asked to stop");
    older.stopped().await?;

    let serving = serving_document(root).ok_or("one server of this build must serve")?;
    assert_eq!(serving.identity, rift_binary_identity()?);
    first.cancel().await?;
    second.cancel().await?;
    let survivor = serving_document(root).ok_or("the shared server must outlive both")?;
    assert_eq!(survivor.pid, serving.pid);
    let stopped = run_rift(root, &["server", "stop"]).await?;
    require_success(&stopped, "stop the replacing server")?;

    for stderr in [first_stderr.text().await?, second_stderr.text().await?] {
        let connected = connected_pids(&stderr);
        assert_eq!(
            connected,
            [serving.pid],
            "each proxy connects to the one elected server: {}",
            harness::bounded_tail(&stderr)
        );
    }
    failure_window.passed();
    Ok(())
}

/// The pid of every server a proxy's stderr says it connected to, in order.
fn connected_pids(stderr: &str) -> Vec<u32> {
    stderr
        .lines()
        .filter(|line| line.contains("proxy connected to workspace server"))
        .filter_map(|line| {
            let (_, after) = line.split_once(" pid=")?;
            after.split_whitespace().next()?.parse().ok()
        })
        .collect()
}

/// The refusal an agent sees when the workspace cannot produce a server.
///
/// The test holds the election itself and records a server that refuses
/// connections, so adoption always fails and every spawn this proxy makes
/// finds the election already held, losing it the same way a concurrent
/// spawn race's loser does. A lost election keeps the poll waiting for a
/// winner that, here, never comes, so the warmup and the request each wait
/// out one full start window before the generic timeout refusal - this
/// test deliberately spends about two windows of wall clock.
#[tokio::test]
async fn held_election_without_a_server_refuses_with_operator_guidance() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let guard = claim(root)?;
    guard.publish(&ServerLock {
        port: refusing_port_in_range()?,
        token: "a".repeat(SERVER_TOKEN_LENGTH),
        pid: 1,
        identity: rift_binary_identity()?,
        server: rift_protocol::configuration::ServerConfiguration::default(),
        root: None,
        namespace: None,
    })?;

    let (client, stderr) = relayed_proxy_client(root).await?;

    let refusal = within(
        "the unserved workspace's refusal",
        client.call_tool(
            CallToolRequestParams::new("search").with_arguments(arguments(&serde_json::to_value(
                workspace_client::query::tool_params(&workspace_client::query::declaration(
                    "beacon", "lib.rs",
                ))?,
            )?)?),
        ),
    )
    .await?
    .expect_err("a workspace that cannot produce a server must refuse");
    let rmcp::ServiceError::McpError(data) = refusal else {
        panic!("expected a protocol-level refusal, got {refusal:?}");
    };
    assert!(
        data.message.contains(&format!("{START_WAIT_MAX:?}")),
        "the refusal must name the window the caller waited out: {}",
        data.message
    );
    assert!(
        data.message.contains("operator action"),
        "the refusal must name an action the operator can take: {}",
        data.message
    );
    assert!(
        !data.message.contains('`'),
        "the caller has no shell to run a command in: {}",
        data.message
    );

    client.cancel().await?;
    let stderr = stderr.text().await?;
    assert!(
        stderr.contains("recorded server did not answer"),
        "the stale server must be diagnosed: {}",
        harness::bounded_tail(&stderr)
    );
    assert!(
        stderr.contains("upstream warmup did not connect"),
        "{}",
        harness::bounded_tail(&stderr)
    );
    drop(guard);
    failure_window.passed();
    Ok(())
}

/// The refusal an agent sees when the workspace's own spawned server
/// exists but cannot bind its configured port: the detached spawn
/// succeeds, the child reports a typed startup failure and exits before publishing
/// a lock document. The pinned listener stays held through the refusal.
#[tokio::test]
async fn a_spawned_server_that_cannot_bind_its_port_names_the_port() -> TestResult {
    let held = held_port_in_range()?;
    let port = held.local_addr()?.port();
    // Keep startup diagnostics below the capture limit for this untruncated refusal case.
    let directory = laid_out_workspace(
        &[("lib.rs", LIBRARY)],
        &format!("port = {port}\n[logs]\nstderr_limit = '1kb'\n"),
    )?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let client = proxy_client(root).await?;
    let refusal = within(
        "the refusal from a server that could not bind its port",
        client.call_tool(
            CallToolRequestParams::new("search").with_arguments(arguments(&serde_json::to_value(
                workspace_client::query::tool_params(&workspace_client::query::declaration(
                    "beacon", "lib.rs",
                ))?,
            )?)?),
        ),
    )
    .await?
    .expect_err("a spawned server that cannot bind its port must refuse the call");
    let rmcp::ServiceError::McpError(data) = refusal else {
        panic!("expected a protocol-level refusal, got {refusal:?}");
    };
    assert_eq!(
        data.message,
        format!(
            "port {port} on 127.0.0.1 is in use by another process; stop that process, or \
             set another port with `rift config set server.port <port>`"
        )
    );
    let wire_error: wire::ErrorData = serde_json::from_value(
        data.data
            .expect("spawn refusal retains typed wire classification"),
    )?;
    assert_eq!(wire_error.code, wire::ErrorCode::TemporarilyUnavailable);
    assert_eq!(wire_error.retry, wire::RetryDirective::SameRequest);
    assert!(
        !data.message.contains('\u{1b}'),
        "a server whose stderr is a pipe writes no terminal escape codes into it: {}",
        data.message
    );
    assert!(
        !data.message.contains("server_already_serving"),
        "a genuine bind failure must not be mistaken for a lost election: {}",
        data.message
    );

    client.cancel().await?;
    drop(held);
    failure_window.passed();
    Ok(())
}

/// An MCP client starts `rift mcp` without `RUST_LOG`, and the proxy's stderr is the log that
/// client keeps: its lifecycle `info` lines stay there by default.
#[tokio::test]
async fn proxy_stderr_keeps_lifecycle_lines_without_rust_log() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let (client, stderr) = harness::relayed_proxy_client_without_rust_log(root).await?;
    assert_beacon(&beacon_lookup(&client).await?);
    client.cancel().await?;

    let stderr = stderr.text().await?;
    assert!(
        stderr.contains("MCP proxy ready"),
        "{}",
        harness::bounded_tail(&stderr)
    );
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn proxy_stderr_carries_lifecycle_lines_and_never_the_token() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);

    let (client, stderr) = relayed_proxy_client(root).await?;
    assert_beacon(&beacon_lookup(&client).await?);
    let token = serving_document(root)
        .ok_or("the elected server must serve")?
        .token;
    client.cancel().await?;

    let stderr = stderr.text().await?;
    for line in ["MCP proxy starting", "MCP proxy ready", "MCP proxy stopped"] {
        assert!(
            stderr.contains(line),
            "{line}: {}",
            harness::bounded_tail(&stderr)
        );
    }
    assert!(
        !stderr.contains(&token),
        "the bearer token must never reach stderr"
    );
    assert!(
        !stderr.contains(&root.display().to_string()),
        "tracing exposed the workspace root: {}",
        harness::bounded_tail(&stderr)
    );
    failure_window.passed();
    Ok(())
}

/// Incoming references use the configured engine through the real CLI proxy.
#[tokio::test]
async fn live_proxied_read_resolves_incoming_references() -> TestResult {
    use workspace_client::query;

    if !live_engine_gate::engine_live() {
        return Ok(());
    }
    let directory = rust_engine_workspace()?;
    let root = directory.path();
    rust_engine::require_rust_analyzer(root);
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let client = proxy_client(root).await?;
    await_workspace_ready(&client).await?;
    let target = proxied_call(
        &client,
        "search",
        &serde_json::to_value(query::tool_params(&query::declaration("beacon", "hub.rs"))?)?,
    )
    .await?;
    let [target] = query::rows(&target)? else {
        return Err(format!("one beacon declaration: {target}").into());
    };
    let seed = query::iri(target, "symbol")?;
    let result = proxied_engine_call(
        &client,
        "search",
        &json!({"query":format!("SELECT DISTINCT ?caller {{ ?caller :references <{seed}> }}")}),
    )
    .await?;
    let callers = query::rows(&result)?;
    assert_eq!(callers.len(), 2, "{result}");
    assert!(
        callers
            .iter()
            .any(|row| query::iri(row, "caller").is_ok_and(|id| id.ends_with("/caller"))),
        "the module-scope import also references beacon: {result}"
    );
    eprintln!("live proxied incoming references: {callers:?}");
    let caller = callers
        .iter()
        .find_map(|row| {
            query::iri(row, "caller")
                .ok()
                .filter(|id| id.ends_with("#total"))
        })
        .ok_or_else(|| format!("incoming references must reach total: {result}"))?;
    let request = workspace_client::symbol_source_request(
        caller,
        &rift_protocol::identity::SymbolNamespace::Local,
        "caller.rs",
    )?;
    let exact = proxied_call(&client, "symbols", &request).await?;
    let (uri, start, end) = caller_source_range(&exact)?;
    let resource = client
        .read_resource(rmcp::model::ReadResourceRequestParams::new(uri.to_string()))
        .await?;
    let source_text = resource
        .contents
        .first()
        .and_then(|content| match content {
            rmcp::model::ResourceContents::TextResourceContents { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .ok_or("caller source bytes")?;
    let original = harness::RUST_PROJECT_CALLER
        .get(start..end)
        .ok_or("original caller range")?;
    assert_eq!(source_text, original, "{exact}");
    let workspace = within(
        "workspace map",
        client.read_resource(rmcp::model::ReadResourceRequestParams::new("rift://map")),
    )
    .await??;
    let configuration = resource_json(&workspace, "rift://map")?;
    let rust = configuration["languages"]
        .as_array()
        .ok_or("workspace must list languages")?
        .iter()
        .find(|language| language["language"] == "rust")
        .ok_or("workspace must report Rust")?;
    assert_eq!(rust["lsp"]["process"], "rust", "{configuration}");
    // Reference reads settle without flycheck; the resource reports all engine work.
    assert!(
        matches!(rust["lsp"]["state"].as_str(), Some("analyzing" | "ready")),
        "{configuration}"
    );
    assert_eq!(
        fs::read_to_string(root.join("hub.rs"))?,
        harness::RUST_PROJECT_HUB
    );
    client.cancel().await?;
    require_success(
        &run_rift(root, &["server", "stop"]).await?,
        "stop after reference read",
    )?;
    failure_window.passed();
    Ok(())
}

fn caller_source_range(
    exact: &serde_json::Value,
) -> TestResult<(rift_protocol::identity::SourceAddress, usize, usize)> {
    let uri = rift_protocol::identity::SourceAddress::parse(
        exact["sources"][0]["source"]
            .as_str()
            .ok_or("caller source")?,
    )?;
    assert_eq!(
        uri.target(),
        &rift_protocol::identity::SourceTarget::Path("caller.rs".into())
    );
    let range = uri.range().ok_or("caller range")?;
    let start = usize::try_from(range.start)?;
    let end = usize::try_from(range.end)?;
    Ok((uri, start, end))
}

#[tokio::test]
async fn proxy_query_page_reads_the_files_after_an_edit_and_a_removal() -> TestResult {
    use workspace_client::query;
    let directory = laid_out_workspace(
        &[
            ("Cargo.toml", harness::RUST_PROJECT_MANIFEST),
            ("lib.rs", LIBRARY),
        ],
        "",
    )?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let client = proxy_client(root).await?;
    await_workspace_ready(&client).await?;
    let request = query::declaration("beacon", "lib.rs");
    let original = workspace_client::query_after_population(&client, &request).await?;
    let [syntax_element] = query::rows(&original)? else {
        return Err(format!("one original declaration syntax element: {original}").into());
    };
    let symbol = query::iri(syntax_element, "symbol")?;
    assert_eq!(
        query::iri(syntax_element, "unit")?,
        "rift://source?namespace=local&path=lib.rs"
    );
    let start = query::literal(syntax_element, "start")?.parse::<usize>()?;
    let end = query::literal(syntax_element, "end")?.parse::<usize>()?;
    let source = LIBRARY
        .get(start..end)
        .ok_or("original syntax element range")?;
    assert_eq!(query::literal(syntax_element, "source")?, source);
    let candidate_request = workspace_client::symbol_source_request(
        symbol,
        &rift_protocol::identity::SymbolNamespace::Local,
        "lib.rs",
    )?;
    let exact = proxied_call(&client, "symbols", &candidate_request).await?;
    assert_eq!(exact["symbol"], candidate_request["symbol"]);
    let uri = exact["sources"][0]["source"]
        .as_str()
        .ok_or("candidate source address")?;
    let resource = client
        .read_resource(rmcp::model::ReadResourceRequestParams::new(uri))
        .await?;
    let returned = resource
        .contents
        .first()
        .and_then(|content| match content {
            rmcp::model::ResourceContents::TextResourceContents { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .ok_or("source bytes")?;
    assert_eq!(returned, source);
    // A page names no stored answer: the same request reads the files as they are now.
    let page = serde_json::to_value(query::tool_params(&query::result_page(&request, 1))?)?;
    for removed in [false, true] {
        if removed {
            fs::remove_file(root.join("lib.rs"))?;
        } else {
            fs::write(root.join("lib.rs"), "pub fn changed() {}\n")?;
        }
        let mut observed = false;
        for _ in 0..SEARCH_POPULATION_POLLS_MAX {
            let current = proxied_call(
                &client,
                "search",
                &json!({"query":"ASK { ?symbol :name 'changed' }"}),
            )
            .await?;
            if current["answer"]["value"] == !removed {
                observed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            observed,
            "current index must observe the edit or removal before the page read"
        );
        let reread = proxied_call(&client, "search", &page).await?;
        assert_eq!(
            query::rows(&reread)?,
            &[] as &[serde_json::Value],
            "the page reads the files after the {}: {reread}",
            if removed { "removal" } else { "edit" }
        );
    }
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}
