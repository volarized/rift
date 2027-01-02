//! Real descendants and a foreign process, observed through gated heartbeats.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::time::Duration;

use rift_core::ProjectPath;
use rift_lsp::session::{EngineLaunch, EngineSession};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

const BOUND: Duration = Duration::from_secs(10);
const REQUEST_BOUND: Duration = Duration::from_secs(1);

fn python() -> &'static str {
    if cfg!(windows) { "python" } else { "python3" }
}

struct Fixture {
    workspace: tempfile::TempDir,
    launch: EngineLaunch,
    listener: TcpListener,
    foreign: Child,
    foreign_stream: TcpStream,
}

impl Fixture {
    async fn new(mode: &str) -> Self {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("engine.py"),
            include_str!("fixtures/process_tree.py"),
        )
        .expect("fixture script");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address").to_string();
        let foreign = Command::new(python())
            .arg(workspace.path().join("engine.py"))
            .args(["foreign", &address])
            .kill_on_drop(true)
            .spawn()
            .expect("foreign child");
        let (mut foreign_stream, _) = bounded(listener.accept())
            .await
            .expect("foreign connection");
        assert_eq!(
            bounded(foreign_stream.read_u8())
                .await
                .expect("foreign role"),
            b'f'
        );
        heartbeat(&mut foreign_stream).await;
        let launch = EngineLaunch {
            program: python().to_owned(),
            arguments: vec![
                "engine.py".to_owned(),
                "leader".to_owned(),
                address,
                mode.to_owned(),
            ],
            environment: BTreeMap::new(),
            initialization_options: None,
            startup_timeout: BOUND,
            request_timeout: REQUEST_BOUND,
            settle_delay: Duration::ZERO,
            stderr_capture_bytes: 4096,
        };
        Self {
            workspace,
            launch,
            listener,
            foreign,
            foreign_stream,
        }
    }

    fn start(&self) -> JoinHandle<Result<EngineSession, rift_error::RiftError>> {
        let root = self.workspace.path().to_owned();
        let launch = self.launch.clone();
        tokio::spawn(async move { EngineSession::start(launch, &root).await })
    }

    async fn tree(&self) -> (TcpStream, TcpStream) {
        let (mut first, _) = bounded(self.listener.accept())
            .await
            .expect("first connection");
        let first_name = bounded(first.read_u8()).await.expect("first role");
        let (mut second, _) = bounded(self.listener.accept())
            .await
            .expect("second connection");
        let second_name = bounded(second.read_u8()).await.expect("second role");
        let (mut descendant, leader) = match (first_name, second_name) {
            (b'd', b'l') => (first, second),
            (b'l', b'd') => (second, first),
            names => panic!("unexpected connections: {names:?}"),
        };
        heartbeat(&mut descendant).await;
        (descendant, leader)
    }

    async fn prove(&mut self, descendant: &mut TcpStream) {
        ended(descendant).await;
        self.foreign_stream
            .write_all(b"p")
            .await
            .expect("ping foreign");
        heartbeat(&mut self.foreign_stream).await;
        assert!(self.foreign.try_wait().expect("foreign status").is_none());
        self.finish_foreign().await;
    }

    // The foreign child inherits the test's output pipes. Wait for it to close them.
    async fn finish_foreign(&mut self) {
        self.foreign_stream
            .write_all(b"q")
            .await
            .expect("release foreign child");
        let status = bounded(self.foreign.wait()).await.expect("foreign exit");
        assert!(status.success(), "foreign exit: {status}");
    }
}

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(BOUND, future)
        .await
        .expect("process gate deadline")
}

/// The closed connection proves that its process ended; Windows reports a kill as a reset.
/// The deadline only fails a stuck test.
async fn ended(stream: &mut TcpStream) {
    let read = bounded(stream.read(&mut [0])).await;
    let failure = read.as_ref().err().map(std::io::Error::kind);
    let reset = cfg!(windows) && failure == Some(ErrorKind::ConnectionReset);
    assert!(reset || matches!(read, Ok(0)), "still connected: {read:?}");
}

async fn heartbeat(stream: &mut TcpStream) {
    assert_eq!(bounded(stream.read_u8()).await.expect("heartbeat"), b'h');
}

async fn gate(stream: &mut TcpStream, expected: u8) {
    assert_eq!(
        bounded(stream.read_u8()).await.expect("leader gate"),
        expected
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Shutdown,
    Drop,
    StartupTimeout,
    CancelStart,
    Crash,
    ShutdownTimeout,
    CancelShutdown,
    RequestTimeout,
    #[cfg(unix)]
    Escaped,
    #[cfg(unix)]
    Stderr,
}
impl End {
    fn mode(self) -> &'static str {
        match self {
            Self::StartupTimeout | Self::CancelStart => "startup",
            Self::ShutdownTimeout | Self::CancelShutdown => "shutdown",
            Self::RequestTimeout => "request",
            #[cfg(unix)]
            Self::Escaped => "escaped",
            #[cfg(unix)]
            Self::Stderr => "escaped_crash",
            _ => "normal",
        }
    }
}
async fn exercise(ending: End) {
    let mut fixture = Fixture::new(ending.mode()).await;
    if ending == End::StartupTimeout {
        fixture.launch.startup_timeout = Duration::from_secs(5);
    }
    let start = fixture.start();
    let (mut descendant, mut leader) = fixture.tree().await;
    gate(&mut leader, b'i').await;
    let _retained = match ending {
        End::StartupTimeout => {
            assert!(bounded(start).await.expect("start task").is_err());
            None
        }
        End::CancelStart => {
            start.abort();
            assert!(start.await.expect_err("cancelled start").is_cancelled());
            ended(&mut leader).await;
            None
        }
        _ => {
            let session = bounded(start)
                .await
                .expect("start task")
                .expect("initialized");
            Box::pin(end_session(ending, session, &mut leader, &mut descendant)).await
        }
    };
    fixture.prove(&mut descendant).await;
}
async fn end_session(
    ending: End,
    mut session: EngineSession,
    leader: &mut TcpStream,
    descendant: &mut TcpStream,
) -> Option<EngineSession> {
    descendant.write_all(b"p").await.expect("live descendant");
    heartbeat(descendant).await;
    match ending {
        End::Drop => {
            #[cfg(unix)]
            let (recorder, mut records) = rift_tracing::ScopedRecorder::builder()
                .install()
                .expect("recorder");
            drop(session);
            #[cfg(unix)]
            {
                assert!(
                    records
                        .queued_records()
                        .iter()
                        .any(|record| record.message() == "engine group ended")
                );
                drop(recorder);
            }
        }
        End::Crash => {
            crash(leader).await;
            return Some(session);
        }
        #[cfg(unix)]
        End::Stderr => {
            crash(leader).await;
            assert!(
                Box::pin(bounded(session.shutdown()))
                    .await
                    .text
                    .contains("engine started")
            );
            descendant.write_all(b"p").await.expect("escaped heartbeat");
            heartbeat(descendant).await;
            descendant
                .write_all(b"q")
                .await
                .expect("release escaped child");
        }
        End::CancelShutdown => {
            let stopping = tokio::spawn(session.shutdown());
            gate(leader, b's').await;
            stopping.abort();
            assert!(
                stopping
                    .await
                    .expect_err("cancelled shutdown")
                    .is_cancelled()
            );
            ended(leader).await;
        }
        End::RequestTimeout => {
            request_timeout(&mut session, leader).await;
            return Some(session);
        }
        _ => {
            Box::pin(bounded(session.shutdown())).await;
        }
    }
    None
}

async fn request_timeout(session: &mut EngineSession, leader: &mut TcpStream) {
    let path = ProjectPath::new("lib.rs").expect("path");
    let request = session.references(&path, lsp_types::Position::new(0, 0));
    tokio::pin!(request);
    // The timeout kills the job before the request returns. Read the leader's
    // acknowledgement while it is alive, before Windows can reset its socket.
    tokio::select! {
        biased;
        () = gate(leader, b'r') => {},
        result = &mut request => panic!("request finished before the leader gate: {result:?}"),
    }
    let error = bounded(request)
        .await
        .expect_err("the leader withholds its reply");
    assert_eq!(
        error.slug(),
        rift_error::errors::lsp::engine_timed_out::SLUG
    );
    ended(leader).await;
}

async fn crash(leader: &mut TcpStream) {
    leader.write_all(b"c").await.expect("crash gate");
    ended(leader).await;
}
macro_rules! cases {
    ($($name:ident: $ending:ident),* $(,)?) => {$(
        #[tokio::test]
        async fn $name() { exercise(End::$ending).await; }
    )*};
}
cases! {
    shutdown_ends_descendants_and_keeps_foreign_child: Shutdown,
    drop_ends_descendants_and_keeps_foreign_child: Drop,
    startup_timeout_ends_descendants_and_keeps_foreign_child: StartupTimeout,
    cancelled_start_ends_descendants_and_keeps_foreign_child: CancelStart,
    idle_engine_crash_ends_descendants_and_keeps_foreign_child: Crash,
    shutdown_timeout_ends_descendants_and_keeps_foreign_child: ShutdownTimeout,
    cancelled_shutdown_ends_descendants_and_keeps_foreign_child: CancelShutdown,
    request_timeout_ends_descendants_and_keeps_foreign_child: RequestTimeout,
}
#[cfg(unix)]
cases! {
    shutdown_lets_engine_end_an_escaped_child: Escaped,
    escaped_descendant_cannot_hold_stderr_shutdown_open: Stderr,
}

#[cfg(unix)]
#[tokio::test]
async fn drop_ends_a_leader_that_left_its_group() {
    let mut fixture = Fixture::new("moved").await;
    let start = fixture.start();
    let (mut descendant, mut leader) = fixture.tree().await;
    gate(&mut leader, b'i').await;
    drop(
        bounded(start)
            .await
            .expect("start task")
            .expect("initialized"),
    );
    ended(&mut leader).await;
    fixture.prove(&mut descendant).await;
}

#[cfg(windows)]
#[tokio::test]
async fn batch_launcher_ends_its_child_and_grandchild() {
    for name in ["engine shim.cmd", "engine shim.BAT"] {
        let mut fixture = Fixture::new("normal").await;
        let folder = fixture.workspace.path().join("node_modules/.bin");
        std::fs::create_dir_all(&folder).expect("script folder");
        std::fs::write(folder.join(name), "@python %*\r\n").expect("batch script");
        fixture.launch.program = format!("node_modules/.bin/{name}");
        let start = fixture.start();
        let (mut descendant, mut leader) = fixture.tree().await;
        gate(&mut leader, b'i').await;
        drop(
            bounded(start)
                .await
                .expect("start task")
                .expect("initialized"),
        );
        ended(&mut leader).await;
        fixture.prove(&mut descendant).await;
    }
}

#[cfg(windows)]
#[tokio::test]
async fn batch_name_without_a_folder_is_not_taken_from_the_workspace() {
    let mut fixture = Fixture::new("normal").await;
    let name = "workspace-engine.cmd";
    std::fs::write(fixture.workspace.path().join(name), "@python %*\r\n").expect("batch script");
    fixture.launch.program = name.to_owned();
    assert!(bounded(fixture.start()).await.expect("start task").is_err());
    fixture.finish_foreign().await;
}
