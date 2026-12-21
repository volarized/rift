//! A repository of nineteen worktrees under the default limit of sixteen: the newest are
//! indexed after the start without a request, a new worktree is indexed and the oldest held
//! one leaves, and a read of a worktree beyond the limit is served. The files are one line
//! each, so every build is short.

use crate::global_api;
use crate::hermetic_search;
use crate::workspace_client::{self, TestResult, resource_json};

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rift_history::fixture::{commit_all, git, init};
use rift_mcp::{BuildCheckout, TokenCheck, serve_repository_elected};
use rmcp::ServiceExt as _;
use rmcp::model::ReadResourceRequestParams;
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use tokio_util::sync::CancellationToken;

type Client = RunningService<RoleClient, ()>;

/// The default `[server] workspaces`.
const LIMIT: usize = 16;

/// Failure bound on one wait; never a way to order two events.
const WAIT_MAX: Duration = Duration::from_secs(40);

/// Linked worktrees at the start: with the main worktree, nineteen.
const LINKED: usize = 18;

fn name(number: usize) -> String {
    format!("w{number:02}")
}

fn add_worktree(main: &Path, parent: &Path, number: usize) -> TestResult<PathBuf> {
    let path = parent.join(name(number));
    git(
        main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            path.to_str().ok_or("temporary path is UTF-8")?,
            "HEAD",
        ],
    );
    // The creation time orders the worktrees: each one is made after the last.
    std::thread::sleep(Duration::from_millis(30));
    Ok(std::fs::canonicalize(path)?)
}

fn configure_repository(main: &Path) -> TestResult {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    std::fs::write(
        main.join("rift.toml"),
        format!(
            "{}[server]\nport = {port}\n",
            hermetic_search::HERMETIC_TABLES
        ),
    )?;
    global_api::configure_empty(main)?;
    Ok(())
}

fn client_config(
    port: u16,
    worktree: Option<&Path>,
) -> TestResult<StreamableHttpClientTransportConfig> {
    let mut config =
        StreamableHttpClientTransportConfig::with_uri(format!("http://127.0.0.1:{port}/api/mcp"));
    if let Some(worktree) = worktree {
        config.custom_headers.insert(
            reqwest::header::HeaderName::from_static("x-rift-workspace-root"),
            reqwest::header::HeaderValue::from_str(
                worktree.to_str().ok_or("temporary path is UTF-8")?,
            )?,
        );
    }
    Ok(config)
}

/// The folder names of the worktrees whose index the server holds, by the map.
async fn held(client: &Client) -> TestResult<BTreeSet<String>> {
    let answer = client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await?;
    let body = resource_json(&answer, "rift://map")?;
    let mut names = BTreeSet::new();
    for row in body["worktrees"].as_array().ok_or("map worktrees")? {
        if row["indexed"] == true {
            let folder = row["folder"].as_str().ok_or("worktree folder")?;
            names.insert(
                Path::new(folder)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or("folder name")?
                    .to_owned(),
            );
        }
    }
    Ok(names)
}

/// Waits until the map holds exactly `expected` (the main worktree is `example-project`).
async fn await_held(client: &Client, expected: &BTreeSet<String>) -> TestResult {
    let deadline = tokio::time::Instant::now() + WAIT_MAX;
    loop {
        let now = held(client).await?;
        if now == *expected {
            return Ok(());
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "held worktrees {now:?}, expected {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn expected(numbers: impl IntoIterator<Item = usize>) -> BTreeSet<String> {
    std::iter::once("example-project".to_owned())
        .chain(numbers.into_iter().map(name))
        .collect()
}

#[tokio::test]
async fn the_newest_worktrees_stay_indexed_as_worktrees_come_and_reads_arrive() -> TestResult {
    let directory = tempfile::tempdir()?;
    let main = directory.path().join("example-project");
    std::fs::create_dir(&main)?;
    init(&main);
    std::fs::write(main.join("lib.rs"), "pub fn beacon() {}\n")?;
    configure_repository(&main)?;
    commit_all(&main, "add source");
    let main = std::fs::canonicalize(main)?;
    let parent = directory.path().join("trees");
    std::fs::create_dir(&parent)?;
    let mut roots = Vec::new();
    for number in 1..=LINKED {
        roots.push(add_worktree(&main, &parent, number)?);
    }
    let serving = rift_mcp::repository::repository_serving(&main).ok_or("fixture repository")?;
    let shutdown = CancellationToken::new();
    let server = serve_repository_elected(
        serving,
        shutdown.clone(),
        rift_index::WorkspaceIndexLimits::default(),
        TokenCheck::Skipped,
        BuildCheckout::Unversioned,
    )
    .await?;
    let port = server.port();
    let client = ()
        .serve(StreamableHttpClientTransport::from_config(client_config(
            port, None,
        )?))
        .await?;

    // After the start the main worktree and the fifteen newest others are indexed, with no
    // request naming any of them.
    await_held(&client, &expected(LINKED - (LIMIT - 1) + 1..=LINKED)).await?;

    // A new worktree is indexed and the oldest held one leaves.
    roots.push(add_worktree(&main, &parent, LINKED + 1)?);
    await_held(&client, &expected(LINKED - (LIMIT - 1) + 2..=LINKED + 1)).await?;

    // A read of a worktree beyond the limit is served, and the oldest held one leaves.
    let oldest = ()
        .serve(StreamableHttpClientTransport::from_config(client_config(
            port,
            Some(&roots[0]),
        )?))
        .await?;
    workspace_client::await_worktree_ready(&oldest, &format!("worktree={}", name(1))).await?;
    let after_read = held(&client).await?;
    assert!(after_read.contains(&name(1)), "{after_read:?}");
    assert_eq!(after_read.len(), LIMIT, "{after_read:?}");
    assert!(
        !after_read.contains(&name(LINKED - (LIMIT - 1) + 2)),
        "{after_read:?}"
    );
    oldest.cancel().await?;

    client.cancel().await?;
    shutdown.cancel();
    let (guard, _, stopped) = server.stopped(Duration::from_secs(10)).await;
    stopped?;
    drop(guard);
    Ok(())
}
