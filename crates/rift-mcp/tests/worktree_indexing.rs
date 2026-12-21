//! A repository of nineteen worktrees under the default limit of sixteen: the newest are
//! indexed after the start without a request, a new worktree is indexed and the oldest held
//! one leaves, a worktree with a read in progress stays, and a read of a worktree beyond the
//! limit is served. The files are one line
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

/// The body of the request [`HeldRead`] sends: a whole `initialize`.
const BODY: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"held-read","version":"0"}}}"#;

/// One request of a worktree whose body is sent in two parts: it is a read in progress from
/// the head to the end of the body, ordered by the test alone.
struct HeldRead {
    stream: tokio::net::TcpStream,
}

impl HeldRead {
    async fn start(port: u16, worktree: &Path) -> TestResult<Self> {
        use tokio::io::AsyncWriteExt as _;
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        let head = format!(
            "POST /api/mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n\
             x-rift-workspace-root: {}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            worktree.to_str().ok_or("temporary path is UTF-8")?,
            BODY.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&BODY.as_bytes()[..10]).await?;
        stream.flush().await?;
        Ok(Self { stream })
    }

    /// Sends the rest of the body and checks the answer is a served one.
    async fn finish(&mut self) -> TestResult {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        self.stream.write_all(&BODY.as_bytes()[10..]).await?;
        self.stream.flush().await?;
        let mut answer = Vec::new();
        tokio::time::timeout(WAIT_MAX, self.stream.read_to_end(&mut answer)).await??;
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains("\"result\""), "{answer}");
        Ok(())
    }
}

/// Waits until the server counts `count` requests in progress, by its status.
async fn await_running(port: u16, count: u64) -> TestResult {
    let deadline = tokio::time::Instant::now() + WAIT_MAX;
    loop {
        let status: serde_json::Value = reqwest::get(format!("http://127.0.0.1:{port}/api/status"))
            .await?
            .json()
            .await?;
        if status["tasks"]["running"] == count {
            return Ok(());
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "running requests: {status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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

    // A worktree with a read in progress never leaves. The oldest held one is read by a
    // request whose body stays unsent: the server counts the read until the body ends.
    let reading = LINKED - (LIMIT - 1) + 2;
    let reader_root = &roots[reading - 1];
    let mut read = HeldRead::start(port, reader_root).await?;
    await_running(port, 1).await?;
    // A second, whole read of that worktree is served meanwhile: the held one is routed.
    let probe = ()
        .serve(StreamableHttpClientTransport::from_config(client_config(
            port,
            Some(reader_root),
        )?))
        .await?;
    workspace_client::await_worktree_ready(&probe, &format!("worktree={}", name(reading))).await?;
    probe.cancel().await?;
    // Another worktree is admitted: the oldest one without a read leaves, not the one read.
    roots.push(add_worktree(&main, &parent, LINKED + 2)?);
    let kept: BTreeSet<_> = std::iter::once(reading)
        .chain(reading + 2..=LINKED + 2)
        .collect();
    await_held(&client, &expected(kept)).await?;
    // The read ends once its body does, and the worktree is still indexed.
    read.finish().await?;
    assert!(held(&client).await?.contains(&name(reading)));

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
    assert!(!after_read.contains(&name(reading + 2)), "{after_read:?}");
    oldest.cancel().await?;

    client.cancel().await?;
    shutdown.cancel();
    let (guard, _, stopped) = server.stopped(Duration::from_secs(10)).await;
    stopped?;
    drop(guard);
    Ok(())
}
