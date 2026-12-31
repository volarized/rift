//! A repository of nineteen worktrees under the default limit of sixteen: the newest are
//! indexed after the start without a request, a new worktree is indexed and the oldest held
//! one leaves, a worktree with a read in progress stays, and a read of a worktree beyond the
//! limit is served. The order of leaving is the latest activity (D13): a read, a sync and a
//! `HEAD` move each make a worktree newest, and an old worktree an agent reads stays while a
//! newer idle one leaves. The order cases run nine worktrees under a limit of six: the rule
//! does not depend on the size. The files are one line each, so every build is short.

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

/// Failure bound on one step of a wait (no progress for this long); never a way to order two
/// events.
const WAIT_MAX: Duration = Duration::from_secs(40);

/// Linked worktrees at the start: with the main worktree, nineteen.
const LINKED: usize = 18;

/// The `[server] workspaces` of the order cases: the main worktree and five linked ones, so
/// a worktree made newest stays beside the three that arrive after it.
const ORDER_LIMIT: usize = 6;

/// Linked worktrees at the start of an order case.
const ORDER_LINKED: usize = 8;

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

/// Configures the repository at `main`; `workspaces` of `None` keeps the default limit.
fn configure_repository(main: &Path, workspaces: Option<usize>) -> TestResult {
    let port = crate::serving_port::assigned_port()?;
    let limit = workspaces.map_or_else(String::new, |count| format!("workspaces = {count}\n"));
    std::fs::write(
        main.join("rift.toml"),
        format!(
            "{}[server]\nport = {port}\n{limit}",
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
        if row["state"]["state"] == "indexed" {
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
///
/// The bound is per step, not for the whole set: each change of the held set (one more
/// worktree indexed, one released) restarts the stall window, so the wait ends when the
/// background builds stop making progress, never at a fixed time over all of them.
async fn await_held(client: &Client, expected: &BTreeSet<String>) -> TestResult {
    await_worktrees(expected, || held(client)).await
}

/// Waits for the background worker to record the only worktree's completed build.
pub(crate) async fn await_recorded_index(root: &Path) -> TestResult {
    use rift_mcp::index_management::{WorktreeState, worktree_states};

    await_worktrees(&BTreeSet::from([root.to_path_buf()]), async || {
        Ok(worktree_states(root)?
            .into_iter()
            .filter(|entry| matches!(entry.state, WorktreeState::Indexed { .. }))
            .map(|entry| entry.root)
            .collect())
    })
    .await
}

async fn await_worktrees<T: Ord + std::fmt::Debug>(
    expected: &BTreeSet<T>,
    mut held: impl AsyncFnMut() -> TestResult<BTreeSet<T>>,
) -> TestResult {
    let mut last = held().await?;
    let mut deadline = tokio::time::Instant::now() + WAIT_MAX;
    loop {
        if last == *expected {
            return Ok(());
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "held worktrees {last:?} made no progress, expected {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = held().await?;
        if now != last {
            deadline = tokio::time::Instant::now() + WAIT_MAX;
            last = now;
        }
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

/// A served repository: the main worktree and its linked ones.
struct Served {
    _directory: tempfile::TempDir,
    main: PathBuf,
    parent: PathBuf,
    roots: Vec<PathBuf>,
    port: u16,
    client: Client,
    shutdown: CancellationToken,
    server: rift_mcp::ElectedServer,
}

impl Served {
    /// Eighteen linked worktrees under the default limit.
    async fn start() -> TestResult<Self> {
        Self::start_with(LINKED, None).await
    }

    /// The repository of an order case, once its newest worktrees are held.
    async fn start_order() -> TestResult<Self> {
        let served = Self::start_with(ORDER_LINKED, Some(ORDER_LIMIT)).await?;
        await_held(&served.client, &expected(OLDEST..=ORDER_LINKED)).await?;
        Ok(served)
    }

    async fn start_with(linked: usize, workspaces: Option<usize>) -> TestResult<Self> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().join("example-project");
        std::fs::create_dir(&main)?;
        init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn beacon() {}\n")?;
        configure_repository(&main, workspaces)?;
        commit_all(&main, "add source");
        let main = std::fs::canonicalize(main)?;
        let parent = directory.path().join("trees");
        std::fs::create_dir(&parent)?;
        let mut roots = Vec::new();
        for number in 1..=linked {
            roots.push(add_worktree(&main, &parent, number)?);
        }
        let serving =
            rift_mcp::repository::repository_serving(&main).ok_or("fixture repository")?;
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
        Ok(Self {
            _directory: directory,
            main,
            parent,
            roots,
            port,
            client,
            shutdown,
            server,
        })
    }

    /// The linked worktree `number`, counted from 1.
    fn root(&self, number: usize) -> &Path {
        &self.roots[number - 1]
    }

    /// Makes the next linked worktree and answers its number.
    fn add_next(&mut self) -> TestResult<usize> {
        let number = self.roots.len() + 1;
        self.roots
            .push(add_worktree(&self.main, &self.parent, number)?);
        Ok(number)
    }

    /// A whole read of linked worktree `number`: its answer ends the request.
    async fn read(&self, number: usize) -> TestResult {
        let client = ()
            .serve(StreamableHttpClientTransport::from_config(client_config(
                self.port,
                Some(self.root(number)),
            )?))
            .await?;
        workspace_client::await_worktree_ready(&client, &format!("worktree={}", name(number)))
            .await?;
        client.cancel().await?;
        Ok(())
    }

    /// A sync request of linked worktree `number`, accepted by the server.
    async fn sync(&self, number: usize) -> TestResult {
        let answer = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}/api/index/sync", self.port))
            .header(
                "x-rift-workspace-root",
                self.root(number)
                    .to_str()
                    .ok_or("temporary path is UTF-8")?,
            )
            .json(&serde_json::json!({"mode": "initial"}))
            .send()
            .await?;
        assert!(
            answer.status().is_success(),
            "sync of {}: {}",
            name(number),
            answer.status()
        );
        Ok(())
    }

    async fn stop(self) -> TestResult {
        self.client.cancel().await?;
        self.shutdown.cancel();
        let (guard, _, stopped) = self.server.stopped(Duration::from_secs(10)).await;
        stopped?;
        drop(guard);
        Ok(())
    }
}

/// After the start the main worktree and the fifteen newest others are held.
fn initial() -> BTreeSet<String> {
    expected(LINKED - (LIMIT - 1) + 1..=LINKED)
}

#[tokio::test]
async fn the_newest_worktrees_stay_indexed_as_worktrees_come_and_reads_arrive() -> TestResult {
    let mut served = Served::start().await?;
    let port = served.port;
    // After the start the main worktree and the fifteen newest others are indexed, with no
    // request naming any of them.
    await_held(&served.client, &initial()).await?;

    // A new worktree is indexed and the oldest held one leaves.
    served.add_next()?;
    await_held(
        &served.client,
        &expected(LINKED - (LIMIT - 1) + 2..=LINKED + 1),
    )
    .await?;

    // A worktree with a read in progress never leaves. The oldest held one is read by a
    // request whose body stays unsent: the server counts the read until the body ends.
    let reading = LINKED - (LIMIT - 1) + 2;
    let mut read = HeldRead::start(port, served.root(reading)).await?;
    await_running(port, 1).await?;
    // A second, whole read of that worktree is served meanwhile: the held one is routed.
    served.read(reading).await?;
    // Another worktree is admitted: the oldest one without a read leaves, not the one read.
    served.add_next()?;
    let kept: BTreeSet<_> = std::iter::once(reading)
        .chain(reading + 2..=LINKED + 2)
        .collect();
    await_held(&served.client, &expected(kept)).await?;
    // The read ends once its body does, and the worktree is still indexed.
    read.finish().await?;
    assert!(held(&served.client).await?.contains(&name(reading)));

    // A read of a worktree beyond the limit is served, and the oldest held one leaves.
    served.read(1).await?;
    let after_read = held(&served.client).await?;
    assert!(after_read.contains(&name(1)), "{after_read:?}");
    assert_eq!(after_read.len(), LIMIT, "{after_read:?}");
    assert!(!after_read.contains(&name(reading + 2)), "{after_read:?}");

    served.stop().await
}

/// The oldest worktree an order case holds at its start, and the one an activity makes newest.
const OLDEST: usize = ORDER_LINKED - (ORDER_LIMIT - 1) + 1;

/// After the activity on `OLDEST`, a new worktree is admitted: the oldest idle worktree
/// leaves, which is the next one, and `OLDEST` stays.
async fn assert_oldest_stays(served: &mut Served) -> TestResult {
    let admitted = served.add_next()?;
    let kept: BTreeSet<_> = std::iter::once(OLDEST)
        .chain(OLDEST + 2..=admitted)
        .collect();
    await_held(&served.client, &expected(kept)).await
}

#[tokio::test]
async fn a_read_makes_a_worktree_newest() -> TestResult {
    let mut served = Served::start_order().await?;
    served.read(OLDEST).await?;
    assert_oldest_stays(&mut served).await?;
    served.stop().await
}

#[tokio::test]
async fn a_sync_makes_a_worktree_newest() -> TestResult {
    let mut served = Served::start_order().await?;
    served.sync(OLDEST).await?;
    assert_oldest_stays(&mut served).await?;
    served.stop().await
}

#[tokio::test]
async fn a_head_move_makes_a_worktree_newest() -> TestResult {
    let mut served = Served::start_order().await?;
    git(
        served.root(OLDEST),
        &["commit", "--allow-empty", "-q", "-m", "move head"],
    );
    assert_oldest_stays(&mut served).await?;
    served.stop().await
}

#[tokio::test]
async fn an_old_worktree_that_an_agent_reads_stays_while_a_newer_idle_one_leaves() -> TestResult {
    let mut served = Served::start_order().await?;
    // The oldest worktree of all is beyond the limit; its read brings it back and the oldest
    // held one leaves.
    served.read(1).await?;
    let first = held(&served.client).await?;
    assert!(first.contains(&name(1)), "{first:?}");
    assert!(!first.contains(&name(OLDEST)), "{first:?}");
    // Three more worktrees arrive: the idle ones, newer than worktree 1 by creation, leave
    // in their order, and worktree 1 stays.
    let mut admitted = 0;
    for _ in 0..3 {
        admitted = served.add_next()?;
    }
    let kept: BTreeSet<_> = std::iter::once(1).chain(OLDEST + 4..=admitted).collect();
    await_held(&served.client, &expected(kept)).await?;
    served.stop().await
}

#[tokio::test]
async fn main_publishes_an_edit_beside_a_new_worktrees_first_publication() -> TestResult {
    let mut served = Served::start_with(1, None).await?;
    workspace_client::await_worktree_ready(&served.client, "worktree=.").await?;
    let added = served.add_next()?;
    std::fs::write(served.main.join("lib.rs"), "pub fn edited() {}\n")?;
    let request = workspace_client::tool_request(
        "search",
        &serde_json::json!({
            "context": "worktree=.",
            "query": "ASK { ?s a :Symbol; :name 'edited' }"
        }),
    );
    let (read, edited) = tokio::join!(
        served.read(added),
        workspace_client::call_retrying_acceptance(&served.client, request),
    );
    assert_eq!(edited?["answer"]["value"], true);
    read?;
    served.stop().await
}
