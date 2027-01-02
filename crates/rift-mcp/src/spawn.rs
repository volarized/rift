//! Detached spawning of one workspace's `rift server` process.
//!
//! The CLI's `rift server start` and the stdio proxy start the workspace's
//! server the same way: this binary again, as `rift server start
//! --foreground`, fully detached from the caller's terminal and process
//! group. The poll constants for waiting on the spawned server's published
//! lock document live beside the spawn, so every caller shares one meaning
//! of "the server came up in time".

use std::fmt::Debug;
use std::fs::File;
use std::io::{self, Read, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

mod executable;
mod process;
pub(crate) use executable::ClientExecutable;
use process::{Child, Command, Stdio, detached_command_for, spawn_detached};

use rift_core::{CapturedStream, STREAM_READ_BYTES, STREAM_TOTAL_BYTES_MAX};
use rift_error::{RiftError, errors};

/// A startup refusal the child can report without disclosing its captured output.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
pub enum StartupFailure {
    /// The election file was locked when the child tried to claim it.
    ServerAlreadyServing,
    /// The server cannot write its state on this file system.
    ReadOnlyFileSystem,
    /// The configured port is occupied.
    PortInUse {
        /// The occupied loopback port.
        port: u16,
    },
    /// Every port in the configured range is occupied.
    PortsExhausted {
        /// The first configured loopback port.
        port_min: u16,
        /// The last configured loopback port.
        port_max: u16,
    },
}

impl StartupFailure {
    /// Selects the registered startup refusals whose evidence is safe to forward.
    #[must_use]
    pub fn of(error: &RiftError) -> Option<Self> {
        let port = |key| {
            error
                .context()
                .find(|(name, _)| *name == key)?
                .1
                .parse()
                .ok()
        };
        if error.slug() == errors::cli::server_already_serving::SLUG {
            Some(Self::ServerAlreadyServing)
        } else if error.slug() == errors::mcp::http_port_in_use::SLUG {
            Some(Self::PortInUse {
                port: port("port")?,
            })
        } else if error.slug() == errors::mcp::http_ports_exhausted::SLUG {
            Some(Self::PortsExhausted {
                port_min: port("port_min")?,
                port_max: port("port_max")?,
            })
        } else if matches!(
            error.slug(),
            errors::mcp::election_storage_failed::SLUG | errors::index::database_failed::SLUG
        ) && std::error::Error::source(error)
            .and_then(|source| source.downcast_ref::<io::Error>())
            .is_some_and(|source| source.kind() == io::ErrorKind::ReadOnlyFilesystem)
        {
            Some(Self::ReadOnlyFileSystem)
        } else {
            None
        }
    }

    pub(crate) fn error(self) -> RiftError {
        match self {
            Self::ServerAlreadyServing => errors::cli::server_already_serving().error(),
            Self::ReadOnlyFileSystem => errors::mcp::election_storage_failed()
                .operation("write server state")
                .path(Path::new(rift_core::constants::RIFT_STATE_DIRECTORY))
                .source(io::Error::new(
                    io::ErrorKind::ReadOnlyFilesystem,
                    "Read-only file system",
                ))
                .error(),
            Self::PortInUse { port } => errors::mcp::http_port_in_use().port(port).error(),
            Self::PortsExhausted { port_min, port_max } => errors::mcp::http_ports_exhausted()
                .port_min(port_min)
                .port_max(port_max)
                .error(),
        }
    }
}

/// The two independent streams retained after a failed captured start.
#[derive(Debug)]
pub(crate) struct StartupRefusal {
    pub(crate) stderr: CapturedStream,
    pub(crate) reason: Option<StartupFailure>,
}

/// Bytes of a detached server's startup stderr kept verbatim; the rest is
/// only counted, the same split [`CapturedStream`] reports for captured streams.
const STARTUP_STDERR_CAPTURE_BYTES: usize = 8 << 10;

/// Each detached start replaces this file in the launch workspace's state
/// directory with the new server's standard error.
pub const SERVER_STDERR_FILE_NAME: &str = "server.stderr";
/// Pause between presence probes while waiting on a workspace's server.
pub const PRESENCE_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Longest wait for a spawned server to publish its lock document.
///
/// A start poll runs `START_WAIT_MAX / PRESENCE_POLL_INTERVAL` = 300
/// bounded iterations.
pub const START_WAIT_MAX: Duration = Duration::from_secs(30);
/// Probe attempts one start waits: [`START_WAIT_MAX`] over the interval.
pub const START_POLL_ATTEMPT_COUNT: u32 = 300;
/// Most detached servers one start spawns.
///
/// A spawned server loses the start election whenever its claim meets any
/// lock on the election file, a probe's shared lock included: Windows
/// releases a closed handle's locks lazily, so a probe that already let go
/// can still hold one. A lost child is replaced once a new exclusive claim
/// can proceed. If the count is spent, the rest of the start window passes
/// as a wait.
pub const START_SPAWN_COUNT_MAX: u32 = 4;

/// Bytes at the end of a detached server's stderr file read to classify its
/// exit: the refusal a server exits on is the last thing it writes there.
const EXIT_STDERR_TAIL_BYTES: u64 = 8 << 10;

/// Builds the detached-server command every spawn shares: this binary
/// again, `server start --foreground`, run inside `root`, off this
/// process's terminal and process group. Stdin and stdout are always
/// null; the caller sets stderr's policy before spawning.
///
/// # Errors
///
/// Returns the underlying failure when this binary's own path cannot be
/// read.
fn detached_command(root: &Path) -> Result<Command, io::Error> {
    let program = std::env::current_exe()?;
    Ok(server_command(&program, root))
}

fn server_command(program: &Path, root: &Path) -> Command {
    detached_command_for(program, ["server", "start", "--foreground"], root)
}

fn detached_command_with_owner(
    root: &Path,
    owner: &rift_protocol::identity::SymbolNamespace,
) -> Result<Command, RiftError> {
    let scope = owner.local_scope()?;
    let mut command = detached_command(root).map_err(|source| {
        errors::cli::server_spawn_failed()
            .operation("prepare detached server")
            .source(source)
            .error()
    })?;
    command.args(["--scope", &scope]);
    Ok(command)
}

/// Spawns `rift server start --foreground` for `root`, fully detached,
/// with its stderr routed to the workspace's [`SERVER_STDERR_FILE_NAME`].
///
/// The child runs this same binary with `root` as its working directory and
/// inherits this process's environment - it serves the workspace the caller
/// addressed - with stdin null, stderr on the file this start
/// creates, and its own process group, so it survives the caller's exit
/// and its terminal. The returned handle is this process's view of its own
/// child: the caller polls the published lock document for the server, and
/// asks the handle whether the child is still running when that document
/// does not appear. An exited child is reaped by that ask, or by the init
/// process once the handle is gone.
///
/// Losing the election race is not a spawn failure: a child that finds the
/// workspace already served exits on its own, and the caller's poll adopts
/// whoever won.
///
/// Used by `rift server start`. `rift mcp` has no file to point an agent
/// at and uses `spawn_detached_server_with_captured_stderr` instead.
///
/// # Errors
///
/// Returns the underlying failure when this binary's path cannot be read
/// or the process cannot be spawned; callers classify it for their own
/// surface. A stderr file that cannot be created is reported and the
/// child's stderr is discarded. In that case the child reports a startup
/// refusal on stdout, which otherwise goes to null.
pub fn spawn_detached_server(root: &Path, state: &Path) -> Result<SpawnedServer, io::Error> {
    spawn_with_stderr_file(detached_command(root)?, state)
}

/// [`spawn_detached_server`] for a server that replaces this process on its own decision: the
/// new server ends again when a stop was asked meanwhile.
///
/// # Errors
///
/// The failures of [`spawn_detached_server`].
pub fn spawn_replacement_server(root: &Path, state: &Path) -> Result<SpawnedServer, io::Error> {
    let mut command = detached_command(root)?;
    command.arg("--replacement");
    spawn_with_stderr_file(command, state)
}

/// Launches a one-shot index sync through the same platform process adapter as the server.
pub(crate) fn spawn_detached_index(
    root: &Path,
    (mode, max_revisions, selection): (&'static str, Option<u64>, &[String]),
    log: File,
) -> io::Result<u32> {
    let program = std::env::current_exe()?;
    let revisions = max_revisions.map(|revisions| format!("--max-revisions={revisions}"));
    let mut args = vec!["index", "sync", mode];
    args.extend(revisions.as_deref());
    args.extend(selection.iter().map(String::as_str));
    let mut command = detached_command_for(program, args, root);
    command.stderr(Stdio::from(log));
    spawn_detached(&mut command).map(|child| child.id())
}

/// Spawns a detached server with its fixed local scope and independent stderr file.
///
/// # Errors
/// Returns the existing spawn failure for an invalid owner, root, or process.
pub fn spawn_detached_server_with_owner(
    root: &Path,
    owner: &rift_protocol::identity::SymbolNamespace,
) -> Result<SpawnedServer, RiftError> {
    let command = detached_command_with_owner(root, owner)?;
    let state = crate::storage::workspace_state_directory(root, owner)?;
    spawn_with_stderr_file(command, &state).map_err(|source| {
        errors::cli::server_spawn_failed()
            .operation("spawn detached server")
            .source(source)
            .error()
    })
}

/// Spawns `command` with stderr at [`stderr_file_path`], or discarded when
/// that file cannot be created.
fn spawn_with_stderr_file(command: Command, state: &Path) -> Result<SpawnedServer, io::Error> {
    let path = state.join(SERVER_STDERR_FILE_NAME);
    let destination = stderr_destination_result(stderr_file_in(state), &path);
    spawn_with_stderr_output(command, destination, path)
}

fn spawn_with_stderr_output(
    mut command: Command,
    destination: Option<File>,
    path: PathBuf,
) -> Result<SpawnedServer, io::Error> {
    let stderr = destination.is_some().then_some(path);
    if stderr.is_none() {
        command.arg("--startup-report").stdout(Stdio::piped());
    }
    command.stderr(destination.map_or_else(Stdio::null, Stdio::from));
    let mut child = spawn_detached(&mut command)?;
    let reason = startup_report(&mut child);
    record_spawn(
        child.id(),
        if reason.is_some() { "piped" } else { "null" },
        if stderr.is_some() { "file" } else { "null" },
    );
    Ok(SpawnedServer {
        child,
        stderr,
        reason,
    })
}

/// Records one detached server this process spawned: its process identifier and where
/// each standard stream goes. The child inherits none of this process's streams: stdin
/// is null, stdout is null or piped, and stderr is `file`, `piped`, or `null`.
fn record_spawn(pid: u32, stdout: &'static str, stderr: &'static str) {
    rift_tracing::info!(
        component = "mcp",
        pid,
        stdin = "null",
        stdout,
        stderr,
        "detached server spawned"
    );
}

/// Records that the detached server `pid` exited, with its exit code when this process
/// waited for it and the platform reported one.
fn record_exit(pid: Option<u32>, exit_code: Option<i32>) {
    rift_tracing::info!(component = "mcp", pid, exit_code, "spawned server exited");
}

/// The startup log of the checkout currently at `root`.
///
/// # Errors
/// Returns an error when the checkout cannot be identified.
pub fn stderr_file_path(root: &Path) -> Result<PathBuf, RiftError> {
    Ok(crate::storage::WorkspaceIdentity::open(root)?
        .state
        .join(SERVER_STDERR_FILE_NAME))
}

fn stderr_destination_result(result: io::Result<File>, path: &Path) -> Option<File> {
    match result {
        Ok(file) => Some(file),
        Err(error) => {
            rift_tracing::warn!(
                component = "mcp",
                path = %path.display(),
                %error,
                "the server stderr file could not be created; the detached server's stderr is \
                 discarded"
            );
            None
        }
    }
}

#[cfg(test)]
fn stderr_file(root: &Path) -> io::Result<File> {
    stderr_file_in(
        &crate::storage::WorkspaceIdentity::open(root)
            .map_err(io::Error::other)?
            .state,
    )
}

/// The previous server can still write after releasing the election. Replace the file
/// so its last write at the old offset cannot push the new server's error out of the tail.
fn stderr_file_in(state: &Path) -> io::Result<File> {
    let lease = rift_index::repository_generation::lease_linked_store(state, true)?;
    std::fs::create_dir_all(state)?;
    let staged = tempfile::NamedTempFile::new_in(state)?;
    hold_output(staged.as_file(), lease.as_deref())?;
    let (file, staged) = staged.keep()?;
    // As in the election, use rename so Windows can replace an open file.
    std::fs::rename(&staged, state.join(SERVER_STDERR_FILE_NAME)).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;
    Ok(file)
}

/// On Unix the shared lock follows the redirected descriptor into the child.
/// Windows cleanup instead opens the file denying concurrent writers.
pub(crate) fn hold_output(file: &File, lease: Option<&File>) -> io::Result<()> {
    if cfg!(unix) && lease.is_some() {
        file.try_lock_shared()?;
    }
    Ok(())
}

/// One detached server this process spawned.
#[derive(Debug)]
#[must_use = "a spawned server is watched through `is_running`"]
pub struct SpawnedServer {
    child: Child,
    /// The stderr file this start created for the child, when it could.
    stderr: Option<PathBuf>,
    /// The same typed refusals as the proxy receives, when there is no log.
    reason: Option<std::thread::JoinHandle<Option<StartupFailure>>>,
}

impl SpawnedServer {
    /// The child's process id, as the operator sees it in `ps`.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Whether the child has not exited yet.
    ///
    /// Never blocks: an exited child is reaped and answers `false`. A child
    /// whose state cannot be observed answers `false` too, so a caller
    /// never reports a server it cannot see as still starting; a running
    /// child it missed is found by the next probe through the election it
    /// holds.
    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

/// Spawns `rift server start --foreground` for `root`, fully detached,
/// with its startup stderr captured on a background thread.
///
/// `rift mcp` has no terminal of its own to show a failing spawn's
/// diagnostics: the caller polls the published lock document exactly as
/// [`spawn_detached_server`]'s callers do, and inspects the returned
/// [`StartupCapture`] when the child exits before that document appears.
///
/// # Errors
///
/// Returns the registered failure when the owner is invalid, the process cannot be
/// spawned, or its stderr pipe was not handed over.
pub(crate) fn spawn_detached_server_with_captured_stderr(
    root: &Path,
    program: &Path,
    owner: &rift_protocol::identity::SymbolNamespace,
) -> Result<StartupCapture, RiftError> {
    let command = captured_command(root, program, owner)?;
    capture_command(command).map_err(|source| {
        errors::cli::server_spawn_failed()
            .operation("spawn detached server")
            .source(source)
            .error()
    })
}

fn captured_command(
    root: &Path,
    program: &Path,
    owner: &rift_protocol::identity::SymbolNamespace,
) -> Result<Command, RiftError> {
    let scope = owner.local_scope()?;
    let mut command = server_command(program, root);
    if !matches!(owner, rift_protocol::identity::SymbolNamespace::Local) {
        command.args(["--scope", &scope]);
    }
    Ok(command)
}

fn capture_command(mut command: Command) -> Result<StartupCapture, io::Error> {
    command.arg("--startup-report");
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    let mut child = spawn_detached(&mut command)?;
    record_spawn(child.id(), "piped", "piped");
    let Some(stderr) = child.stderr.take() else {
        return Err(io::Error::other(
            "the spawned server's stderr pipe was not handed over",
        ));
    };
    let mut capture = StartupCapture::spawn(stderr);
    capture.pid = Some(child.id());
    capture.reason = startup_report(&mut child);
    Ok(capture)
}

fn startup_report(child: &mut Child) -> Option<std::thread::JoinHandle<Option<StartupFailure>>> {
    child.stdout.take().map(|stream| {
        std::thread::spawn(move || {
            let report = drain_until_closed(stream, 256);
            serde_json::from_str(&report.text).ok()
        })
    })
}

/// A spawned server's captured standard error, read on a background
/// thread for as long as the pipe stays open.
///
/// The read loop never stops at the drain ceiling:
/// this process holds the pipe's only reader, and a spawned server that
/// starts successfully keeps running for the rest of the workspace's
/// life, writing to this same pipe. Stopping the read would eventually
/// fill the pipe and block the server's own writes; instead, bytes past
/// [`STARTUP_STDERR_CAPTURE_BYTES`] are read and discarded, and the
/// reported total caps at [`STREAM_TOTAL_BYTES_MAX`] as other captured streams do. The loop ends only at end-of-file, which in practice
/// means the child closed stderr because it exited.
///
/// A caller whose poll finds the server serving drops this value without
/// calling [`exited`](Self::exited) again: the background thread keeps
/// running and keeps discarding on its own, detached from anything this
/// process still holds. Once `rift mcp` itself exits, the pipe's read end
/// closes with it, and the daemon's later stderr writes fail with a
/// broken pipe rather than blocking - the daemon outlives the proxy, and
/// nothing reads its stderr again after that point.
#[derive(Debug)]
pub(crate) struct StartupCapture {
    drain: Option<std::thread::JoinHandle<CapturedStream>>,
    reason: Option<std::thread::JoinHandle<Option<StartupFailure>>>,
    /// The spawned server's process identifier, when a spawn started the capture.
    pid: Option<u32>,
}

impl StartupCapture {
    /// Starts draining `stream` in the background.
    pub(crate) fn spawn(stream: impl Read + Send + 'static) -> Self {
        Self {
            drain: Some(std::thread::spawn(move || {
                drain_until_closed(stream, STARTUP_STDERR_CAPTURE_BYTES)
            })),
            pid: None,
            reason: None,
        }
    }

    /// The captured stream once the child closed its end of the pipe - in
    /// practice, once it exited before publishing its lock document.
    /// `None`, and still draining in the background, while the pipe stays
    /// open.
    ///
    /// Never blocks: the background thread is joined only once it has
    /// already finished, so a caller may poll this from an async loop.
    pub(crate) fn exited(&mut self) -> Option<CapturedStream> {
        let finished = self
            .drain
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished);
        if !finished {
            return None;
        }
        self.drain.take().and_then(|handle| handle.join().ok())
    }
}

/// Reads `stream` to end-of-file, keeping the first `capture_bytes` and
/// counting the rest up to [`STREAM_TOTAL_BYTES_MAX`]. The loop never
/// stops early at that ceiling: see
/// [`StartupCapture`]'s doc comment for why it must keep reading.
fn drain_until_closed(mut stream: impl Read, capture_bytes: usize) -> CapturedStream {
    let mut kept: Vec<u8> = Vec::with_capacity(capture_bytes.min(STREAM_READ_BYTES));
    let mut total_bytes: u64 = 0;
    let mut buffer = [0_u8; STREAM_READ_BYTES];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read_bytes) => {
                total_bytes = STREAM_TOTAL_BYTES_MAX.min(total_bytes + read_bytes as u64);
                if kept.len() < capture_bytes {
                    let taken = read_bytes.min(capture_bytes - kept.len());
                    kept.extend_from_slice(&buffer[..taken]);
                }
            }
        }
    }
    CapturedStream {
        text: String::from_utf8_lossy(&kept).into_owned(),
        captured_bytes: kept.len() as u64,
        total_bytes,
        truncated: total_bytes > kept.len() as u64,
    }
}

/// How one spawned server's start ended, once it exited.
#[derive(Debug)]
pub enum StartExit<Failure> {
    /// Its claim met a lock on the election file and it exited on its own.
    LostElection {
        /// The server's stderr, as far as the caller kept it.
        stderr: String,
    },
    /// It exited for any other reason; carries what the caller reports.
    Failed(Failure),
}

impl<Failure> StartExit<Failure> {
    /// The child reports a lost election through the startup pipe or its stderr file.
    fn classified(stderr: String, reason: Option<StartupFailure>, failure: Failure) -> Self {
        if reason == Some(StartupFailure::ServerAlreadyServing) || lost_start_election(&stderr) {
            Self::LostElection { stderr }
        } else {
            Self::Failed(failure)
        }
    }
}

/// Whether a spawned server's stderr names a lost start election: its claim
/// met a lock on the election file - a concurrent starter's, or a probe's the
/// operating system has not released yet - and it exited on its own, printing
/// the same `server_already_serving` refusal an operator sees from `rift
/// server start --foreground`. The marker matches `server_already_serving`,
/// the CLI code for `rift.cli.server_already_serving`.
fn lost_start_election(stderr: &str) -> bool {
    stderr
        .lines()
        .any(|line| line == "    code: server_already_serving")
}

/// A server one start spawned, watched until it exits.
pub trait StartedServer {
    /// What a failed start carries for the caller's report.
    type Failure: Debug;

    /// How the start ended once the server exited, and `None` while it runs.
    ///
    /// Never blocks, and answers an exit once: the caller keeps what it
    /// returned.
    fn observed_exit(&mut self) -> Option<StartExit<Self::Failure>>;
}

impl StartedServer for StartupCapture {
    type Failure = StartupRefusal;

    /// Both streams close before the failed start is classified.
    fn observed_exit(&mut self) -> Option<StartExit<StartupRefusal>> {
        if self
            .reason
            .as_ref()
            .is_some_and(|reason| !reason.is_finished())
        {
            return None;
        }
        let stderr = self.exited()?;
        let reason = self
            .reason
            .take()
            .and_then(|reason| reason.join().ok())
            .flatten();
        record_exit(self.pid, None);
        Some(StartExit::classified(
            stderr.text.clone(),
            reason,
            StartupRefusal { stderr, reason },
        ))
    }
}

/// A detached server that exited before it served.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitedServer {
    /// Its process identifier.
    pub pid: u32,
    /// The failure reported through the startup pipe or the stderr file, if available.
    pub reported: Option<String>,
}

/// The failure an exited server printed on `stderr`: the text of its last `[error]` line,
/// the form every failed command writes where stderr is no terminal.
fn reported_failure(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("[error] "))
        .map(str::to_owned)
}

impl StartedServer for SpawnedServer {
    type Failure = ExitedServer;

    /// The child's exit status is the exit. Its stderr file or startup pipe names the cause.
    fn observed_exit(&mut self) -> Option<StartExit<ExitedServer>> {
        if self
            .reason
            .as_ref()
            .is_some_and(|reason| !reason.is_finished())
        {
            return None;
        }
        let exit_code = match self.child.try_wait() {
            Ok(None) => return None,
            Ok(Some(status)) => status.code(),
            Err(_) => None,
        };
        record_exit(Some(self.pid()), exit_code);
        let stderr = self.stderr.as_deref().map(stderr_tail).unwrap_or_default();
        let reason = self
            .reason
            .take()
            .and_then(|reader| reader.join().ok())
            .flatten();
        let exited = ExitedServer {
            pid: self.pid(),
            reported: reason
                .map(|failure| failure.error().to_string())
                .or_else(|| reported_failure(&stderr)),
        };
        Some(StartExit::classified(stderr, reason, exited))
    }
}

/// The last [`EXIT_STDERR_TAIL_BYTES`] of the stderr file at `path`, or
/// nothing when the file cannot be read.
fn stderr_tail(path: &Path) -> String {
    let read = |path: &Path| -> io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let start = file
            .metadata()?
            .len()
            .saturating_sub(EXIT_STDERR_TAIL_BYTES);
        file.seek(SeekFrom::Start(start))?;
        let mut tail = Vec::new();
        file.take(EXIT_STDERR_TAIL_BYTES).read_to_end(&mut tail)?;
        Ok(tail)
    };
    read(path)
        .map(|tail| String::from_utf8_lossy(&tail).into_owned())
        .unwrap_or_default()
}

/// The detached servers one start spawned, and the latest one as the poll
/// last saw it.
///
/// `rift server start` and the stdio proxy start a workspace's server
/// through this one state: each spawns, then polls, and each poll weighs the
/// latest spawn's exit against the election a probe read after that exit.
#[derive(Debug)]
pub struct StartSpawns<Spawned: StartedServer> {
    latest: SpawnWatch<Spawned>,
    spawn_count: u32,
}

impl<Spawned: StartedServer> Default for StartSpawns<Spawned> {
    fn default() -> Self {
        Self {
            latest: SpawnWatch::Idle,
            spawn_count: 0,
        }
    }
}

/// The latest server one start spawned, as its poll last saw it.
#[derive(Debug)]
enum SpawnWatch<Spawned: StartedServer> {
    /// No spawned server is outstanding: none was spawned, the spawn could
    /// not launch, or the spawn count is spent.
    Idle,
    /// Another start's server held the election when this start began, so nothing was
    /// spawned yet.
    Holder,
    /// The spawned server has not exited yet, as far as the poll saw.
    Running(Spawned),
    /// The spawned server exited; a later poll weighs how.
    Exited(StartExit<Spawned::Failure>),
}

/// One poll iteration's outcome against a possibly still-spawning server.
#[derive(Debug)]
pub enum SpawnPollOutcome<Adopted, Failure> {
    /// The workspace's server answered.
    Ready(Adopted),
    /// The spawned server exited before it started serving, for a reason
    /// other than a lost election, and no process holds the election.
    Failed(Failure),
    /// The spawned server lost the start election, a new claim can proceed,
    /// and the caller has a spawn left.
    ElectionUnheld,
    /// Nothing decided yet: the spawned server is still starting, or it
    /// exited while a lock still blocks another claim.
    Waiting,
}

impl<Spawned: StartedServer> StartSpawns<Spawned> {
    /// A start that waits for the server another start elected. The poll names an unheld
    /// election when that server leaves before it serves.
    #[must_use]
    pub fn behind_holder() -> Self {
        Self {
            latest: SpawnWatch::Holder,
            spawn_count: 0,
        }
    }

    /// Spawns one more server through `launch`, unless
    /// [`START_SPAWN_COUNT_MAX`] spawns already ran; a spent count spawns
    /// nothing, and the caller's poll waits out its window.
    ///
    /// # Errors
    ///
    /// Returns `launch`'s failure; the attempt still counts.
    pub fn spawn(&mut self, launch: impl FnOnce() -> io::Result<Spawned>) -> io::Result<()> {
        self.spawn_with(launch)
    }

    fn spawn_with<Error>(
        &mut self,
        launch: impl FnOnce() -> Result<Spawned, Error>,
    ) -> Result<(), Error> {
        if self.is_spent() {
            self.latest = SpawnWatch::Idle;
            return Ok(());
        }
        self.spawn_count += 1;
        match launch() {
            Ok(spawned) => {
                self.latest = SpawnWatch::Running(spawned);
                Ok(())
            }
            Err(error) => {
                self.latest = SpawnWatch::Idle;
                Err(error)
            }
        }
    }

    /// Whether [`START_SPAWN_COUNT_MAX`] spawns already ran.
    fn is_spent(&self) -> bool {
        self.spawn_count >= START_SPAWN_COUNT_MAX
    }

    /// Whether this start can replace a child that lost the election, or a holder that left.
    #[must_use]
    pub fn can_replace_lost_child(&self) -> bool {
        !self.is_spent()
            && matches!(
                self.latest,
                SpawnWatch::Holder | SpawnWatch::Exited(StartExit::LostElection { .. })
            )
    }

    /// The latest spawn, while the poll has not seen it exit.
    pub fn running(&mut self) -> Option<&mut Spawned> {
        match &mut self.latest {
            SpawnWatch::Running(spawned) => Some(spawned),
            SpawnWatch::Idle | SpawnWatch::Holder | SpawnWatch::Exited(_) => None,
        }
    }

    /// Classifies one poll iteration: an adopted server wins outright;
    /// otherwise the latest spawn's exit, weighed against the election,
    /// decides.
    ///
    /// `election_blocked` is what this iteration's probes found. It decides
    /// only for an exit an earlier iteration observed, so the probe that ends
    /// the wait or sends the caller to spawn again was read after the server
    /// exited.
    pub fn poll<Adopted>(
        &mut self,
        adopted: Option<Adopted>,
        election_blocked: bool,
    ) -> SpawnPollOutcome<Adopted, Spawned::Failure> {
        if let Some(adopted) = adopted {
            return SpawnPollOutcome::Ready(adopted);
        }
        match std::mem::replace(&mut self.latest, SpawnWatch::Idle) {
            SpawnWatch::Running(mut spawned) => {
                self.latest = match spawned.observed_exit() {
                    Some(exit) => SpawnWatch::observed(exit),
                    None => SpawnWatch::Running(spawned),
                };
                SpawnPollOutcome::Waiting
            }
            SpawnWatch::Holder if election_blocked => {
                self.latest = SpawnWatch::Holder;
                SpawnPollOutcome::Waiting
            }
            SpawnWatch::Holder => SpawnPollOutcome::ElectionUnheld,
            SpawnWatch::Exited(exit) if election_blocked => {
                self.latest = SpawnWatch::Exited(exit);
                SpawnPollOutcome::Waiting
            }
            SpawnWatch::Exited(StartExit::LostElection { .. }) if self.is_spent() => {
                let spawn_count = self.spawn_count;
                rift_tracing::warn!(
                    component = "mcp",
                    spawn_count,
                    "the spawn count is spent; the start window passes as a wait"
                );
                SpawnPollOutcome::Waiting
            }
            SpawnWatch::Exited(StartExit::LostElection { .. }) => {
                rift_tracing::info!(
                    component = "mcp",
                    "the election can be claimed after the spawned server lost; spawning again"
                );
                SpawnPollOutcome::ElectionUnheld
            }
            SpawnWatch::Exited(StartExit::Failed(failure)) => SpawnPollOutcome::Failed(failure),
            SpawnWatch::Idle => SpawnPollOutcome::Waiting,
        }
    }
}

impl<Spawned: StartedServer> SpawnWatch<Spawned> {
    /// Records an observed exit, naming a lost election with what the server
    /// printed.
    fn observed(exit: StartExit<Spawned::Failure>) -> Self {
        if let StartExit::LostElection { stderr } = &exit {
            rift_tracing::info!(
                component = "mcp",
                stderr = %stderr,
                "the spawned server lost the start election"
            );
        }
        Self::Exited(exit)
    }
}

impl StartSpawns<StartupCapture> {
    /// A failed launch refuses immediately; only a launched child enters the start poll.
    pub(crate) fn spawn_captured(
        &mut self,
        root: &Path,
        program: &Path,
        owner: &rift_protocol::identity::SymbolNamespace,
    ) -> Result<(), RiftError> {
        self.spawn_with(|| spawn_detached_server_with_captured_stderr(root, program, owner))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::{
        CapturedStream, EXIT_STDERR_TAIL_BYTES, PRESENCE_POLL_INTERVAL, START_POLL_ATTEMPT_COUNT,
        START_SPAWN_COUNT_MAX, START_WAIT_MAX, STARTUP_STDERR_CAPTURE_BYTES, SpawnPollOutcome,
        SpawnWatch, StartExit, StartSpawns, StartupCapture, lost_start_election, stderr_file_path,
        stderr_tail,
    };
    #[cfg(unix)]
    use super::{SpawnedServer, StartedServer};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// Poll attempts while waiting on a spawned child to exit: 10 seconds.
    const EXIT_POLL_ATTEMPT_COUNT: u32 = 100;

    #[test]
    fn read_only_startup_reports_only_the_storage_reason() -> TestResult {
        use super::{StartupFailure, errors, io};
        use crate::failure::{McpErrorExt, WireFailure};
        let failure = |kind| {
            errors::mcp::election_storage_failed()
                .operation("open election file")
                .path(std::path::Path::new("hidden-workspace"))
                .source(io::Error::new(kind, "hidden diagnostic"))
                .error()
        };
        let original = failure(io::ErrorKind::ReadOnlyFilesystem);
        let reason = StartupFailure::of(&original).ok_or("missing storage reason")?;
        let report = serde_json::to_string(&reason)?;
        assert_eq!(report, r#"{"reason":"read_only_file_system"}"#);
        let received: StartupFailure = serde_json::from_str(&report)?;
        let error = received.error();
        assert_eq!(error.slug(), original.slug());
        let reply = error
            .mcp()
            .tool_error(rift_protocol::error::ErrorPhase::Read);
        assert!(reply.message.contains("Read-only file system"), "{reply:?}");
        assert!(!serde_json::to_string(&reply)?.contains("hidden"));
        assert!(StartupFailure::of(&failure(io::ErrorKind::PermissionDenied)).is_none());
        Ok(())
    }

    #[test]
    fn lost_election_report_retries_without_captured_stderr() -> TestResult {
        let refusal = super::errors::cli::server_already_serving()
            .detail("the holder has not published its lock")
            .error();
        let reason = super::StartupFailure::of(&refusal).ok_or("missing election reason")?;
        let report = serde_json::to_string(&reason)?;
        assert_eq!(report, r#"{"reason":"server_already_serving"}"#);
        let mut spawns = exited_with(b"");
        spawns.running().ok_or("missing child")?.reason = Some(std::thread::spawn(move || {
            serde_json::from_str(&report).ok()
        }));
        poll_until_exit_observed(&mut spawns, true);
        assert!(spawns.can_replace_lost_child());
        assert!(matches!(
            spawns.poll::<u32>(None, false),
            SpawnPollOutcome::ElectionUnheld
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn lost_election_report_retries_when_the_log_is_a_directory() -> TestResult {
        let directory = tempfile::tempdir()?;
        std::fs::create_dir_all(stderr_file_path(directory.path())?)?;
        let child = run_detached_script(
            directory.path(),
            r#"[ "$0" = --startup-report ] && echo '{"reason":"server_already_serving"}'; exit 1"#,
        )?;
        let mut spawns = StartSpawns::behind_holder();
        spawns.spawn(|| Ok(child))?;
        for _ in 0..2 {
            assert!(matches!(
                spawns.poll::<u32>(None, true),
                SpawnPollOutcome::Waiting
            ));
        }
        assert!(matches!(
            spawns.poll::<u32>(None, false),
            SpawnPollOutcome::ElectionUnheld
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn read_only_startup_reaches_the_cli_without_a_log_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join(".rift"), b"no log here")?;
        let mut server = run_detached_script(
            directory.path(),
            r#"[ "$0" = --startup-report ] && echo '{"reason":"read_only_file_system"}'; exit 1"#,
        )?;
        let Some(StartExit::Failed(exit)) = server.observed_exit() else {
            return Err("expected a startup refusal".into());
        };
        assert!(
            exit.reported
                .ok_or("missing reason")?
                .contains("Read-only file system")
        );
        Ok(())
    }

    #[test]
    fn detached_owner_scope_uses_the_shared_spelling_without_allocating_state() -> TestResult {
        use rift_protocol::identity::SymbolNamespace;

        let directory = tempfile::tempdir()?;
        for owner in [
            SymbolNamespace::Local,
            SymbolNamespace::NamedLocal {
                name: "api".to_owned(),
            },
        ] {
            let command = super::detached_command_with_owner(directory.path(), &owner)?;
            let scope = owner.local_scope()?;
            let expected = ["server", "start", "--foreground", "--scope", &scope];
            #[cfg(not(windows))]
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                expected.map(std::ffi::OsStr::new)
            );
            #[cfg(windows)]
            {
                let arguments = expected
                    .map(|argument| format!("Text({argument:?})"))
                    .join(", ");
                assert!(
                    format!("{command:?}").contains(&format!("args: [{arguments}]")),
                    "the detached command retains every original argument: {command:?}"
                );
            }
            assert_eq!(command.get_current_dir(), Some(directory.path()));
        }
        assert!(!directory.path().join(".rift").exists());
        Ok(())
    }

    #[test]
    fn captured_local_start_keeps_the_foreground_server_arguments() -> TestResult {
        let directory = tempfile::tempdir()?;
        let program = std::env::current_exe()?;
        let command = super::captured_command(
            directory.path(),
            &program,
            &rift_protocol::identity::SymbolNamespace::Local,
        )?;
        let expected = ["server", "start", "--foreground"];
        #[cfg(not(windows))]
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            expected.map(std::ffi::OsStr::new)
        );
        #[cfg(windows)]
        {
            let arguments = expected
                .map(|argument| format!("Text({argument:?})"))
                .join(", ");
            assert!(format!("{command:?}").contains(&format!("args: [{arguments}]")));
        }
        assert_eq!(command.get_current_dir(), Some(directory.path()));
        Ok(())
    }

    #[test]
    fn a_local_launch_failure_refuses_without_entering_the_start_poll() -> TestResult {
        let directory = tempfile::tempdir()?;
        let mut spawns = StartSpawns::<StartupCapture>::default();
        let missing = directory.path().join("missing-program");
        let error = spawns
            .spawn_captured(
                directory.path(),
                &missing,
                &rift_protocol::identity::SymbolNamespace::Local,
            )
            .expect_err("a failed launch must reach the caller");
        assert_eq!(
            error.slug(),
            rift_error::errors::cli::server_spawn_failed::SLUG
        );
        assert!(spawns.running().is_none());
        assert_eq!(spawns.spawn_count, 1);
        Ok(())
    }

    #[test]
    fn invalid_detached_owner_preserves_registered_failure_before_spawn() -> TestResult {
        use rift_protocol::identity::SymbolNamespace;

        let directory = tempfile::tempdir()?;
        let owner = SymbolNamespace::NamedLocal {
            name: String::new(),
        };
        let error = super::spawn_detached_server_with_owner(directory.path(), &owner)
            .expect_err("an invalid owner must refuse before launching");
        assert_eq!(
            error.slug(),
            rift_error::errors::core::symbol_fqdn_invalid::SLUG
        );
        assert!(!directory.path().join(".rift").exists());
        let mut spawns = StartSpawns::<StartupCapture>::default();
        for count in 1..=START_SPAWN_COUNT_MAX {
            let error = spawns
                .spawn_captured(directory.path(), &std::env::current_exe()?, &owner)
                .expect_err("an invalid captured owner must retain the registered refusal");
            assert_eq!(
                error.slug(),
                rift_error::errors::core::symbol_fqdn_invalid::SLUG
            );
            assert_eq!(spawns.spawn_count, count);
        }
        spawns.spawn_captured(directory.path(), &std::env::current_exe()?, &owner)?;
        assert_eq!(spawns.spawn_count, START_SPAWN_COUNT_MAX);
        assert!(!directory.path().join(".rift").exists());
        Ok(())
    }

    /// Spawns `sh -c script` in the detached shape, the way
    /// `spawn_detached_server` spawns a server, with its stderr on the
    /// workspace's stderr file.
    #[cfg(unix)]
    fn spawn_detached_script(root: &std::path::Path, script: &str) -> TestResult<SpawnedServer> {
        let command = super::detached_command_for("sh", ["-c", script], root);
        let state = crate::storage::WorkspaceIdentity::open(root)?.state;
        Ok(super::spawn_with_stderr_file(command, &state)?)
    }

    /// Runs `script` as [`spawn_detached_script`] does and waits for it to exit.
    #[cfg(unix)]
    fn run_detached_script(root: &std::path::Path, script: &str) -> TestResult<SpawnedServer> {
        let mut spawned = spawn_detached_script(root, script)?;
        assert!(spawned.pid() > 0);
        for _ in 0..EXIT_POLL_ATTEMPT_COUNT {
            if !spawned.is_running()
                && spawned
                    .reason
                    .as_ref()
                    .is_none_or(std::thread::JoinHandle::is_finished)
            {
                return Ok(spawned);
            }
            std::thread::sleep(PRESENCE_POLL_INTERVAL);
        }
        Err("the detached script must exit".into())
    }

    #[cfg(unix)]
    #[test]
    fn a_detached_child_writes_its_stderr_to_the_workspace_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _first = run_detached_script(directory.path(), "echo first start >&2")?;
        assert_eq!(
            std::fs::read_to_string(stderr_file_path(directory.path())?)?,
            "first start\n"
        );

        let _second = run_detached_script(directory.path(), "echo second start >&2")?;
        assert_eq!(
            std::fs::read_to_string(stderr_file_path(directory.path())?)?,
            "second start\n",
            "each start replaces the file"
        );
        Ok(())
    }

    #[test]
    fn removal_round_two_detached_stderr_of_a_bare_repository_uses_common_state() -> TestResult {
        use rift_history::fixture::{commit_all, git, init};
        use std::io::Write as _;
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        init(root);
        std::fs::write(root.join("lib.rs"), "pub fn example() {}")?;
        commit_all(root, "add source");
        git(root, &["clone", "-q", "--bare", ".", "bare.git"]);
        let bare = root.join("bare.git");
        git(
            &bare,
            &["worktree", "add", "-q", "--detach", "../agent-a", "HEAD"],
        );
        let linked = root.join("agent-a");
        let state = crate::workspace_state_directory(
            &linked,
            &rift_protocol::identity::SymbolNamespace::Local,
        )?;
        super::stderr_file(&linked)?.write_all(b"start")?;
        assert!(state.starts_with(bare.canonicalize()?.join(".rift")));
        assert_eq!(
            std::fs::read(state.join(super::SERVER_STDERR_FILE_NAME))?,
            b"start"
        );
        Ok(())
    }

    #[test]
    fn removal_with_git_still_present_keeps_detached_stderr_in_the_linked_store() -> TestResult {
        use std::io::Write as _;
        let main = tempfile::tempdir()?;
        rift_history::fixture::init(main.path());
        std::fs::write(main.path().join("lib.rs"), "pub fn beacon() {}")?;
        rift_history::fixture::commit_all(main.path(), "add source");
        let parent = tempfile::tempdir()?;
        let linked = parent.path().join("agent-a");
        rift_history::fixture::git(
            main.path(),
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("worktree path")?,
                "HEAD",
            ],
        );
        let state = linked.join(".rift");
        std::fs::create_dir(&state)?;
        super::stderr_file(&linked)?.write_all(b"start")?;
        std::fs::remove_dir(&state)
            .expect("Git must be able to remove the listed state folder after server start");
        assert!(
            stderr_file_path(&linked)?
                .starts_with(main.path().canonicalize()?.join(".git/.rift/linked"))
        );
        assert_eq!(std::fs::read(stderr_file_path(&linked)?)?, b"start");
        Ok(())
    }

    #[test]
    fn a_restart_reports_its_error_when_the_previous_server_writes_late() -> TestResult {
        use std::io::Write as _;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let mut previous = super::stderr_file(root)?;
        previous.write_all(&vec![b'x'; usize::try_from(EXIT_STDERR_TAIL_BYTES)? * 2])?;

        // The stop can return when the election is released, before the final exit record.
        let mut replacement = super::stderr_file(root)?;
        writeln!(previous, "status=0  process exits")?;
        writeln!(replacement, "[error] port 6 is in use")?;

        let tail = stderr_tail(&stderr_file_path(root)?);
        assert_eq!(
            super::reported_failure(&tail).as_deref(),
            Some("port 6 is in use")
        );
        assert_eq!(tail, "[error] port 6 is in use\n");
        Ok(())
    }

    /// A spawn records the child's process identifier and where each of its standard
    /// streams goes, and its observed exit records the same identifier and its exit code.
    #[cfg(unix)]
    #[test]
    fn a_detached_child_records_its_spawn_and_its_exit() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let mut spawned = run_detached_script(directory.path(), "exit 3")?;
        assert!(spawned.observed_exit().is_some(), "the script exited");
        drop(recorder);

        let records = drain.queued_records();
        let fields_of = |message: &str| -> TestResult<serde_json::Value> {
            let mut found = records.iter().filter(|record| record.message() == message);
            let record = found.next().ok_or(format!("{message}: {records:?}"))?;
            assert!(found.next().is_none(), "one {message} record");
            assert_eq!(record.level(), "info");
            Ok(serde_json::from_str(record.fields())?)
        };
        let pid = spawned.pid().to_string();
        let spawn = fields_of("detached server spawned")?;
        assert_eq!(spawn["pid"], pid, "{spawn}");
        assert_eq!(spawn["stdin"], "null", "{spawn}");
        assert_eq!(spawn["stdout"], "null", "{spawn}");
        assert_eq!(spawn["stderr"], "file", "{spawn}");
        let exit = fields_of("spawned server exited")?;
        assert_eq!(exit["pid"], pid, "{exit}");
        assert_eq!(exit["exit_code"], "3", "{exit}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_state_directory_discards_the_child_stderr_and_still_spawns() -> TestResult {
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join(".rift"), b"a file in the way")?;
        let mut discarded = run_detached_script(directory.path(), "echo lost >&2")?;
        assert!(!stderr_file_path(directory.path())?.exists());
        assert!(
            matches!(discarded.observed_exit(), Some(StartExit::Failed(_))),
            "an exit with no stderr file to read is a failure, never a lost election"
        );
        Ok(())
    }

    #[test]
    fn start_poll_attempt_count_derives_from_its_window() {
        assert!(
            START_WAIT_MAX >= Duration::from_secs(30),
            "startup includes identity, watch setup, initial catalog, and lexical publication"
        );
        assert_eq!(
            PRESENCE_POLL_INTERVAL * START_POLL_ATTEMPT_COUNT,
            START_WAIT_MAX
        );
    }

    /// A test double whose reads block on a channel, so a test controls
    /// exactly when the simulated pipe closes: sending bytes makes them
    /// available to read, and dropping the sender yields end-of-file. A
    /// sent message larger than one read buffer is retained across calls,
    /// the same way a real pipe's bytes are - a caller that copied only
    /// the first read's worth into `Ok(taken)` and dropped the rest would
    /// silently shrink every oversized message.
    struct BlockingChannelStream {
        receiver: mpsc::Receiver<Vec<u8>>,
        pending: Vec<u8>,
    }

    impl BlockingChannelStream {
        fn new(receiver: mpsc::Receiver<Vec<u8>>) -> Self {
            Self {
                receiver,
                pending: Vec::new(),
            }
        }
    }

    impl std::io::Read for BlockingChannelStream {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.pending.is_empty() {
                match self.receiver.recv() {
                    Ok(bytes) => self.pending = bytes,
                    Err(_closed) => return Ok(0),
                }
            }
            let taken = self.pending.len().min(buffer.len());
            buffer[..taken].copy_from_slice(&self.pending[..taken]);
            self.pending.drain(..taken);
            Ok(taken)
        }
    }

    /// Polls `capture` until it reports the child exited, bounded so a
    /// defect in the drain thread fails the test instead of hanging it.
    fn wait_for_exit(capture: &mut StartupCapture) -> CapturedStream {
        for _ in 0..1_000 {
            if let Some(captured) = capture.exited() {
                return captured;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("the background drain must finish once the stream closes");
    }

    #[test]
    fn test_exited_is_none_while_the_pipe_stays_open() {
        let (_sender, receiver) = mpsc::channel();
        let mut capture = StartupCapture::spawn(BlockingChannelStream::new(receiver));
        assert!(
            capture.exited().is_none(),
            "an open pipe must report no capture yet"
        );
    }

    #[test]
    fn test_exited_reports_the_captured_stream_once_the_pipe_closes() {
        let (sender, receiver) = mpsc::channel();
        let mut capture = StartupCapture::spawn(BlockingChannelStream::new(receiver));
        sender
            .send(b"server failed to bind its port".to_vec())
            .expect("receiver still open");
        drop(sender);
        let captured = wait_for_exit(&mut capture);
        assert_eq!(captured.text, "server failed to bind its port");
        assert!(!captured.truncated);
    }

    #[test]
    fn test_captured_stream_keeps_only_the_configured_prefix() {
        let (sender, receiver) = mpsc::channel();
        let mut capture = StartupCapture::spawn(BlockingChannelStream::new(receiver));
        let overrun = vec![b'x'; STARTUP_STDERR_CAPTURE_BYTES + 64];
        sender.send(overrun.clone()).expect("receiver still open");
        drop(sender);
        let captured = wait_for_exit(&mut capture);
        assert_eq!(captured.captured_bytes, STARTUP_STDERR_CAPTURE_BYTES as u64);
        assert_eq!(captured.total_bytes, overrun.len() as u64);
        assert!(captured.truncated);
    }

    #[test]
    fn test_exited_is_idempotently_none_after_being_taken() {
        let (sender, receiver) = mpsc::channel();
        let mut capture = StartupCapture::spawn(BlockingChannelStream::new(receiver));
        drop(sender);
        let _first = wait_for_exit(&mut capture);
        assert_eq!(
            capture.exited(),
            None,
            "a capture already taken must not be reported twice"
        );
    }

    /// The refusal a spawned server prints when it loses the start election.
    const LOST_ELECTION_STDERR: &[u8] = b"[error] another rift server already serves this workspace\n\n    code: server_already_serving\n    hint: connect to the listed server, or run `rift server stop` before serving again\n";

    /// Spawns watched through `stream` alone: one spawn ran, and its stderr is still draining.
    fn watching(stream: BlockingChannelStream) -> StartSpawns<StartupCapture> {
        StartSpawns {
            latest: SpawnWatch::Running(StartupCapture::spawn(stream)),
            spawn_count: 1,
        }
    }

    /// Spawns watched through a stream that already carried `stderr` and closed.
    fn exited_with(stderr: &[u8]) -> StartSpawns<StartupCapture> {
        let (sender, receiver) = mpsc::channel::<Vec<u8>>();
        let spawns = watching(BlockingChannelStream::new(receiver));
        sender.send(stderr.to_vec()).expect("receiver still open");
        drop(sender);
        spawns
    }

    /// Polls `spawns` with no adoption until the latest spawn's exit is observed, asserting
    /// every poll before it waited; bounded so a defect in the drain fails instead of hanging.
    fn poll_until_exit_observed(spawns: &mut StartSpawns<StartupCapture>, election_held: bool) {
        for _ in 0..1_000 {
            if spawns.running().is_none() {
                return;
            }
            let outcome = spawns.poll::<u32>(None, election_held);
            assert!(
                matches!(outcome, SpawnPollOutcome::Waiting),
                "a poll that observes the exit waits"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("the background drain must finish once the stream closes");
    }

    #[test]
    fn spawn_poll_prefers_adoption_over_a_finished_capture() {
        let mut spawns = exited_with(b"");
        // The capture has finished (the stream closed), and adoption also
        // succeeded on this same iteration: adoption must win, and the
        // capture must never be consulted.
        let startup = spawns.running().expect("the capture must still be present");
        let _ = wait_for_exit(startup);
        let outcome = spawns.poll(Some(7_u32), false);
        assert!(
            matches!(outcome, SpawnPollOutcome::Ready(7)),
            "adoption must win over a finished capture"
        );
    }

    #[test]
    fn spawn_poll_waits_while_the_capture_is_still_open() {
        let (_sender, receiver) = mpsc::channel::<Vec<u8>>();
        let mut spawns = watching(BlockingChannelStream::new(receiver));
        let outcome = spawns.poll::<u32>(None, false);
        assert!(matches!(outcome, SpawnPollOutcome::Waiting));
    }

    /// A spawned server that exited for another reason fails the poll once a probe read
    /// after the exit finds the election unheld, with what the server printed.
    #[test]
    fn spawn_poll_fails_once_the_spawned_server_exited_and_nobody_holds() {
        let mut spawns = exited_with(b"listener bind failed: address in use");
        poll_until_exit_observed(&mut spawns, false);
        let SpawnPollOutcome::Failed(capture) = spawns.poll::<u32>(None, false) else {
            panic!("an exited spawn under a free election must fail the poll");
        };
        assert_eq!(capture.stderr.text, "listener bind failed: address in use");
    }

    /// A failed spawn under another holder's election waits for that holder, which may
    /// still publish; the failure stands once the election is free.
    #[test]
    fn spawn_poll_waits_for_a_holder_after_a_failed_exit() {
        let mut spawns = exited_with(b"listener bind failed: address in use");
        poll_until_exit_observed(&mut spawns, true);
        assert!(
            matches!(spawns.poll::<u32>(None, true), SpawnPollOutcome::Waiting),
            "a held election waits for its holder"
        );
        assert!(
            matches!(spawns.poll::<u32>(None, false), SpawnPollOutcome::Failed(_)),
            "the failure stands once the election is free"
        );
    }

    /// A lost election never fails the poll: while another process holds the
    /// election, the winner may still be binding, and the poll keeps waiting
    /// for it.
    #[test]
    fn spawn_poll_keeps_waiting_while_the_election_the_spawned_server_lost_is_held() {
        let mut spawns = exited_with(LOST_ELECTION_STDERR);
        poll_until_exit_observed(&mut spawns, true);
        for _ in 0..200 {
            let outcome = spawns.poll::<u32>(None, true);
            assert!(
                matches!(outcome, SpawnPollOutcome::Waiting),
                "a spawned server that lost the election to a live holder must keep the poll \
                 waiting for the winner, not fail it"
            );
        }
    }

    /// A lost election that leaves the election unheld has no winner to wait
    /// for, and the poll says so - but only on a probe read after the loss
    /// was observed, since the probe of the observing iteration may predate
    /// the losing server's exit.
    #[test]
    fn spawn_poll_names_an_unheld_election_only_after_the_loss_was_observed() {
        let mut spawns = exited_with(LOST_ELECTION_STDERR);
        poll_until_exit_observed(&mut spawns, false);
        assert!(
            matches!(
                spawns.latest,
                SpawnWatch::Exited(StartExit::LostElection { .. })
            ),
            "the observed loss is recorded"
        );
        assert!(
            matches!(
                spawns.poll::<u32>(None, false),
                SpawnPollOutcome::ElectionUnheld
            ),
            "a later probe that finds the election unheld must send the start to spawn again"
        );
    }

    /// A start that found another start's server waits for it, and spawns its own once that
    /// server left without serving.
    #[test]
    fn spawn_poll_names_an_unheld_election_once_the_awaited_holder_left() {
        let mut spawns = StartSpawns::<StartupCapture>::behind_holder();
        assert!(spawns.can_replace_lost_child());
        assert!(matches!(
            spawns.poll::<u32>(None, true),
            SpawnPollOutcome::Waiting
        ));
        assert!(matches!(
            spawns.poll::<u32>(None, false),
            SpawnPollOutcome::ElectionUnheld
        ));
    }

    /// Below the bound a spawn counts even when it cannot launch; at the bound
    /// nothing launches, and the poll waits out the window.
    #[test]
    fn the_spawn_count_bounds_the_spawns_one_start_makes() {
        let mut spawns = StartSpawns::<StartupCapture> {
            latest: SpawnWatch::Exited(StartExit::LostElection {
                stderr: String::new(),
            }),
            spawn_count: START_SPAWN_COUNT_MAX - 1,
        };
        let refused = spawns.spawn(|| Err(std::io::Error::other("no such program")));
        assert!(refused.is_err(), "a launch failure reaches the caller");
        assert_eq!(spawns.spawn_count, START_SPAWN_COUNT_MAX);
        assert!(
            spawns.running().is_none(),
            "a spawn that cannot launch leaves nothing to watch"
        );

        let spent = spawns.spawn(|| panic!("a spent count must not launch"));
        assert!(spent.is_ok(), "a spent count is no failure of its own");
        assert_eq!(spawns.spawn_count, START_SPAWN_COUNT_MAX);
        assert!(
            matches!(spawns.poll::<u32>(None, false), SpawnPollOutcome::Waiting),
            "with the count spent the poll only waits"
        );
    }

    /// The poll that finds an unheld election with the spawn count spent says the count is
    /// spent and waits; it neither asks for another spawn nor announces one.
    #[test]
    fn a_spent_spawn_count_waits_without_announcing_another_spawn() {
        let mut spawns = StartSpawns::<StartupCapture> {
            latest: SpawnWatch::Exited(StartExit::LostElection {
                stderr: String::new(),
            }),
            spawn_count: START_SPAWN_COUNT_MAX,
        };
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("the default filter parses");
        let outcome = spawns.poll::<u32>(None, false);
        drop(recorder);

        assert!(
            matches!(outcome, SpawnPollOutcome::Waiting),
            "a spent count asks for no spawn: {outcome:?}"
        );
        let messages: Vec<String> = drain
            .queued_records()
            .iter()
            .map(|record| record.message().to_owned())
            .collect();
        assert_eq!(
            messages,
            ["the spawn count is spent; the start window passes as a wait"],
            "the spent poll names the count once and announces no spawn"
        );
    }

    #[test]
    fn lost_start_election_recognizes_the_server_already_serving_marker() {
        assert!(lost_start_election(&String::from_utf8_lossy(
            LOST_ELECTION_STDERR
        )));
    }

    #[test]
    fn lost_start_election_rejects_an_unrelated_startup_failure() {
        assert!(!lost_start_election("listener bind failed: address in use"));
        assert!(!lost_start_election(
            "[error] source contains code: server_already_serving\n\n    code: server_start_failed\n"
        ));
        assert!(!lost_start_election(
            "    code: server_already_serving_extra\n"
        ));
    }

    /// A detached server's exit is read from its status, and the stderr file this start
    /// created for it names why: the refusal it exits on is the last thing it writes.
    #[cfg(unix)]
    #[test]
    fn a_detached_exit_is_classified_from_the_tail_of_its_stderr_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        let lost = format!(
            "printf 'starting\\n{}\\n' >&2",
            String::from_utf8_lossy(LOST_ELECTION_STDERR)
        );
        let mut loser = run_detached_script(directory.path(), &lost)?;
        let Some(StartExit::LostElection { stderr }) = loser.observed_exit() else {
            panic!("the refusal in the stderr file names a lost election");
        };
        assert!(stderr.contains("server_already_serving"), "{stderr}");

        let mut failed = run_detached_script(directory.path(), "echo bind failed >&2; exit 1")?;
        let pid = failed.pid();
        let Some(StartExit::Failed(exited)) = failed.observed_exit() else {
            panic!("any other exit fails");
        };
        assert_eq!((exited.pid, exited.reported), (pid, None));

        let script = "printf '[error] port 6 is in use\\n\\n    code: failed\\n' >&2; exit 1";
        let mut refused = run_detached_script(directory.path(), script)?;
        let Some(StartExit::Failed(exited)) = refused.observed_exit() else {
            panic!("a reported failure is no lost election");
        };
        assert_eq!(exited.reported.as_deref(), Some("port 6 is in use"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_running_detached_server_has_no_exit_yet() -> TestResult {
        let directory = tempfile::tempdir()?;
        let mut running = spawn_detached_script(directory.path(), "sleep 30")?;
        let observed = running.observed_exit();
        running.child.kill()?;
        running.child.wait()?;
        assert!(
            observed.is_none(),
            "a running child has no exit to classify"
        );
        Ok(())
    }

    #[test]
    fn the_stderr_tail_keeps_the_last_bytes_and_reads_nothing_from_a_missing_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("server.stderr");
        assert_eq!(stderr_tail(&path), "", "a missing file reads as nothing");

        let head = "a".repeat(usize::try_from(EXIT_STDERR_TAIL_BYTES)?);
        std::fs::write(&path, format!("{head}the last line\n"))?;
        let tail = stderr_tail(&path);
        assert_eq!(tail.len(), usize::try_from(EXIT_STDERR_TAIL_BYTES)?);
        assert!(tail.ends_with("the last line\n"), "{tail:?}");
        Ok(())
    }
}
