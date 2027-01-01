//! `rift server` lifecycle commands over the workspace election.
//!
//! `start` spawns a detached `rift server start --foreground` and waits for
//! its published lock document, unless a server is already serving; a server
//! still starting gets the same wait with nothing spawned; `stop` asks the
//! recorded server to shut down over its own stop route, and ends a server
//! still starting through the process its election record names; `restart`
//! chains the two; `status` prints one probe's
//! classification and changes nothing. CLI waits are bounded polls over
//! [`rift_mcp::probe`] and, when stopping, the original process handle.

mod list;

pub(crate) use list::ListDocument;

use std::io;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use crate::style::{Format, Glyph, Output, OutputStyle, Report, StatusLine, Stream};
use rift_error::{ErrorContext, RiftError, errors};
use rift_mcp::{
    ExitedServer, PRESENCE_POLL_INTERVAL, START_POLL_ATTEMPT_COUNT, START_WAIT_MAX, ServerPresence,
    SpawnPollOutcome, SpawnedServer, StaleReason, StartSpawns, StartedServer, StopRequestFailure,
    TokenCheck, WorkspaceStorage, probe, read_serving, serve_elected_with_storage,
    spawn_detached_server, spawn_replacement_server,
};
use rift_protocol::lock::{SERVER_LOCK_FILE_NAME, ServerLock};
use rift_tracing::{
    LOG_PAGE_RECORDS_MAX, LogDrain, LogLines, LogQuery, LogReader, LogReads, RunningLogDrain,
    StoredLogRecord, install_panic_hook,
};
use tokio_util::sync::CancellationToken;
use waitpid_any::WaitHandle;

/// Longest wait for an asked server to leave the serving state.
///
/// The stop poll runs at most `STOP_WAIT_MAX / PRESENCE_POLL_INTERVAL` = 100
/// iterations, and stops at this span of elapsed time when its probes are
/// slower than the interval.
const STOP_WAIT_MAX: Duration = Duration::from_secs(10);
/// Probe attempts one stop waits: `STOP_WAIT_MAX` over the interval.
const STOP_POLL_ATTEMPT_COUNT: u32 = 100;
/// How long the whole server-side stop has, shared by every stage under it.
///
/// The stop derives its deadline where the stop begins, never where the
/// server started listening. Four seconds leave time for command startup and
/// process observation within the five-second stop bound. The span
/// also sits under [`STOP_WAIT_MAX`], so the CLI can observe the process leaving.
/// The serve loop is cancelled at once, without waiting on connected clients,
/// the engines shut down in parallel, the index supervisor joins, and the log drain's final
/// flush runs, each taking only what the stage before it left of that
/// deadline.
const SERVER_STOP_DEADLINE: Duration = Duration::from_secs(4);
/// Time the stop keeps for the metrics database close before the final OTLP export stage.
const SERVER_DATABASE_STOP_RESERVE: Duration = Duration::from_millis(500);
/// Time the stop keeps for the log drain's final flush before metrics database close and
/// OTLP shutdown.
const SERVER_LOG_FLUSH_RESERVE: Duration = Duration::from_millis(500);
/// Time the stop keeps for the final OTLP flush and shutdown after every stop record.
/// Earlier stages leave this reserve; export can use all remaining stop time.
const SERVER_EXPORT_STOP_RESERVE: Duration = Duration::from_millis(500);
/// Time a workspace server's stop keeps for the stages after serving and the index
/// close: the log drain's final flush, the metrics database's close, and the OTLP
/// export.
const SERVER_LATER_STAGES_RESERVE: Duration = SERVER_DATABASE_STOP_RESERVE
    .saturating_add(SERVER_LOG_FLUSH_RESERVE)
    .saturating_add(SERVER_EXPORT_STOP_RESERVE);
// The reserves leave the serving stages and the index close a share of the
// stop's deadline: the deadline less every reserve still lands after the instant the stop
// began, so no subtraction of a reserve from the deadline underflows.
const _: () = assert!(
    SERVER_DATABASE_STOP_RESERVE.as_millis()
        + SERVER_LOG_FLUSH_RESERVE.as_millis()
        + SERVER_EXPORT_STOP_RESERVE.as_millis()
        < SERVER_STOP_DEADLINE.as_millis()
);
// Each mode's reserve is a share of the stop's deadline, and a repository server, which runs
// the export and the log drain's final flush and closes no metrics database of its own, keeps
// those two reserves and less than a workspace server.
const _: () = assert!(
    later_stages_reserve(false).as_millis() == SERVER_LATER_STAGES_RESERVE.as_millis()
        && later_stages_reserve(true).as_millis()
            == SERVER_EXPORT_STOP_RESERVE.as_millis() + SERVER_LOG_FLUSH_RESERVE.as_millis()
        && later_stages_reserve(true).as_millis() < later_stages_reserve(false).as_millis()
        && later_stages_reserve(false).as_millis() < SERVER_STOP_DEADLINE.as_millis()
);
// The final log drain, aborted by the stop's deadline at the latest, leaves a five-second
// stop request time to observe the process exit.
const _: () =
    assert!(SERVER_STOP_DEADLINE.as_millis() < rift_mcp::STOP_REQUEST_TIMEOUT.as_millis());
/// Wall-clock span between two polls of the store while following.
const LOG_FOLLOW_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// The form `--tail` accepts, named in every refusal.
const TAIL_COUNT_EXPECTED: &str = "`all`, or a positive integer such as `20`";
/// What a workspace holding no recorded diagnostics prints on stderr.
const NO_RECORDED_LOGS: &str = "no server diagnostics recorded for this workspace yet";
fn stop_timeout(process: &ProcessExit, holder: &ServerLock) -> Result<(), RiftError> {
    let mut builder = errors::cli::server_stop_timed_out()
        .waited(STOP_WAIT_MAX)
        .listening(format!("127.0.0.1:{}", holder.port))
        .pid(holder.pid);
    if let Some(detail) = process.refusal_detail() {
        builder = builder.with(ErrorContext::new("detail", detail));
    }
    builder.fail()
}

fn election_unreleased(process: &ProcessExit, pid: u32) -> Result<(), RiftError> {
    let mut builder = errors::cli::server_election_unreleased()
        .pid(pid)
        .waited(STOP_WAIT_MAX);
    if let Some(detail) = process.refusal_detail() {
        builder = builder.with(ErrorContext::new("detail", detail));
    }
    builder.fail()
}

/// `rift server` subcommands.
#[derive(Debug, clap::Subcommand)]
pub(super) enum ServerCommand {
    /// Start this workspace's server, detached unless --foreground.
    Start {
        /// Serve in this process instead of spawning a detached one.
        #[arg(long)]
        foreground: bool,
        /// How served requests authenticate; `skip` needs --foreground.
        #[arg(
            long,
            value_enum,
            default_value_t = AuthMode::Token,
            value_name = "MODE",
            requires_if("skip", "foreground")
        )]
        auth: AuthMode,
        /// Replace a server that restarts itself: end again when a stop was asked meanwhile.
        #[arg(long, hide = true, requires = "foreground")]
        replacement: bool,
        /// Write a typed startup refusal for the parent proxy on standard output.
        #[arg(long, hide = true, requires = "foreground")]
        startup_report: bool,
    },
    /// Stop this workspace's server.
    Stop,
    /// Stop this workspace's server, then start a fresh detached one.
    Restart,
    /// List running rift servers registered under the home folder.
    List,
    /// Report whether this workspace's server is serving.
    Status,
    /// Print this workspace's server diagnostics in the order the store writes them.
    Logs {
        /// Keep printing records as the server writes them.
        #[arg(short, long)]
        follow: bool,
        /// Print the last COUNT records written, or `all` for every kept record.
        #[arg(short = 'n', long, default_value = "all", value_name = "COUNT")]
        tail: TailCount,
        /// Print only records recorded at or after WHEN: an age such as `10m` or `2h`,
        /// or an RFC 3339 timestamp such as `2026-10-04T20:42:58Z`.
        #[arg(long, value_name = "WHEN", value_parser = LogsBound::parse)]
        since: Option<LogsBound>,
        /// Print only records recorded before WHEN, in the forms `--since` takes.
        #[arg(long, value_name = "WHEN", value_parser = LogsBound::parse)]
        until: Option<LogsBound>,
        /// Print only records at this severity, as the store spells it.
        #[arg(long, value_name = "LEVEL")]
        level: Option<LogLevel>,
        /// Print only records one component emitted, as its spans label it:
        /// index, search, engine, change, or logs.
        #[arg(long, value_name = "NAME")]
        component: Option<String>,
    },
}

/// How many recorded records the initial print carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TailCount {
    /// Every record the store still keeps.
    All,
    /// The newest `count` records.
    Newest(u64),
}

impl FromStr for TailCount {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "all" {
            return Ok(Self::All);
        }
        match text.parse::<u64>() {
            Ok(0) | Err(_) => Err(format!("expected {TAIL_COUNT_EXPECTED}, not {text:?}")),
            Ok(count) => Ok(Self::Newest(count)),
        }
    }
}

/// One bound of the window a logs read selects: an age before the read starts, or one
/// instant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LogsBound {
    /// This long before the read starts.
    Age(rift_protocol::configuration::Duration),
    /// One instant, given in RFC 3339.
    At(jiff::Timestamp),
}

impl LogsBound {
    /// Reads an age in the configuration's duration spelling, or else an RFC 3339
    /// timestamp; the refusal names both forms.
    fn parse(text: &str) -> Result<Self, String> {
        if let Ok(age) = rift_protocol::configuration::Duration::parse(text) {
            return Ok(Self::Age(age));
        }
        text.parse::<jiff::Timestamp>().map(Self::At).map_err(|_| {
            format!(
                "expected an age such as `10m` or an RFC 3339 timestamp such as \
                 `2026-10-04T20:42:58Z`, not {text:?}"
            )
        })
    }

    /// `query` restricted to records recorded at or after this bound: an age through
    /// [`LogQuery::since_age`], on the tracing clock.
    fn since(self, query: LogQuery) -> LogQuery {
        match self {
            Self::Age(age) => query.since_age(Duration::from_millis(age.milliseconds())),
            Self::At(instant) => query.since_ms(instant.as_millisecond()),
        }
    }

    /// `query` restricted to records recorded before this bound: an age through
    /// [`LogQuery::until_age`], on the tracing clock.
    fn until(self, query: LogQuery) -> LogQuery {
        match self {
            Self::Age(age) => query.until_age(Duration::from_millis(age.milliseconds())),
            Self::At(instant) => query.until_ms(instant.as_millisecond()),
        }
    }
}

/// One severity a logs read is restricted to, in the store's own spelling.
///
/// The variants carry no documentation of their own: clap renders a value's
/// doc comment as per-value help, which turns the whole command's help into
/// its long form, and the five levels need no gloss beyond their names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    /// The store's own spelling for this severity.
    const fn label(self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// Where a printed logs read stops.
#[derive(Debug)]
enum LogsMode {
    /// Print what the store holds and return.
    Once,
    /// Print what the store holds, then keep printing what lands.
    Following,
}

/// The clap `--follow` flag as the mode the read dispatches on.
fn logs_mode(follow: bool) -> LogsMode {
    if follow {
        LogsMode::Following
    } else {
        LogsMode::Once
    }
}

/// How a started server authenticates the requests it serves.
///
/// `Skip` exists for the MCP conformance runner, which addresses a server
/// by URL alone and sends no `Authorization` header. It is accepted only
/// beside `--foreground`, so a detached server always checks its token.
/// The variants carry no documentation of their own: clap renders a value's
/// doc comment as per-value help, which turns the whole command's help into
/// its long form.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum AuthMode {
    #[default]
    Token,
    Skip,
}

/// The clap `--auth` value as the policy the transport applies.
fn token_check(auth: AuthMode) -> TokenCheck {
    match auth {
        AuthMode::Token => TokenCheck::Required,
        AuthMode::Skip => TokenCheck::Skipped,
    }
}

/// Where a started server runs.
#[derive(Debug)]
enum StartMode {
    /// Spawn a detached process and wait for its published document.
    Detached,
    /// Serve in this process until interrupted or stopped.
    Foreground,
}

/// The clap `--foreground` flag as the mode everything downstream
/// dispatches on.
fn start_mode(foreground: bool) -> StartMode {
    if foreground {
        StartMode::Foreground
    } else {
        StartMode::Detached
    }
}

/// What a completed server command prints.
#[derive(Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum ServerOutcome {
    /// A server now serves the workspace at the contained address.
    Listening { port: u16, pid: u32 },
    /// A server was already serving; nothing was started.
    AlreadyListening { port: u16, pid: u32 },
    /// A process holds the election without a lock document: a server that is starting, or
    /// an index sync outside Git. Carries the pid its election record names, or the pid of
    /// the server this command spawned.
    Starting { pid: Option<u32> },
    /// The serving server was stopped.
    Stopped,
    /// A status found no server serving the workspace in `folder`.
    NotRunning {
        #[serde(skip)]
        folder: String,
    },
    /// A stop found no server serving the workspace in `folder`.
    NothingToStop {
        #[serde(skip)]
        folder: String,
    },
    /// A probe found the workspace's server serving at the contained
    /// address, built at the contained version.
    Serving {
        port: u16,
        pid: u32,
        version: String,
        /// The worktrees of the served repository; absent outside Git.
        #[serde(skip_serializing_if = "Option::is_none")]
        worktrees: Option<WorktreeStatus>,
        /// Live memory use in bytes.
        #[serde(skip_serializing_if = "Option::is_none")]
        memory_bytes: Option<u64>,
        /// Memory budget in bytes.
        #[serde(skip_serializing_if = "Option::is_none")]
        memory_limit_bytes: Option<u64>,
    },
    /// Lock state exists but names no live server; the next starter
    /// replaces it. Carries why the probe found it stale.
    Stale { reason: StaleCause },
    /// A restart: what its stop and its start each reported.
    Restarted {
        stopped: Box<ServerOutcome>,
        started: Box<ServerOutcome>,
    },
}

/// How many worktrees a server holds against its limit, and how far their indexes are.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct WorktreeStatus {
    /// Workspace slots the running server holds now.
    held: u64,
    /// The most worktrees the server holds (`server.workspaces`).
    limit: u64,
    /// Worktrees of the repository.
    total: u64,
    /// Worktrees whose index is built.
    indexed: u64,
    /// Worktrees whose build runs, with the share done.
    indexing: Vec<IndexingWorktree>,
}

/// A worktree whose build runs.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct IndexingWorktree {
    /// The worktree name, `.` for the main worktree.
    name: String,
    /// Share of the build that is done, from 0 to 100.
    percent: u8,
}

impl WorktreeStatus {
    /// Reads the stored worktree states of the repository at `root`, with `held` the slots
    /// the running server holds now; `None` outside Git or when they cannot be read. A
    /// worktree the server released while idle is no longer held, whatever its stored state.
    fn read(root: &Path, limit: u64, held: u64) -> Option<Self> {
        let entries = rift_mcp::index_management::worktree_states(root).ok()?;
        Some(Self::from_entries(&entries, limit, held)).filter(|status| status.total > 0)
    }

    fn from_entries(
        entries: &[rift_mcp::index_management::WorktreeEntry],
        limit: u64,
        held: u64,
    ) -> Self {
        use rift_mcp::index_management::WorktreeState;
        let count = |keep: &dyn Fn(&WorktreeState) -> bool| {
            u64::try_from(entries.iter().filter(|entry| keep(&entry.state)).count())
                .unwrap_or(u64::MAX)
        };
        Self {
            held,
            limit,
            total: u64::try_from(entries.len()).unwrap_or(u64::MAX),
            indexed: count(&|state| matches!(state, WorktreeState::Indexed { .. })),
            indexing: entries
                .iter()
                .filter_map(|entry| match entry.state {
                    WorktreeState::Indexing { percent } => Some(IndexingWorktree {
                        name: entry.name.clone().unwrap_or_else(|| ".".to_owned()),
                        percent,
                    }),
                    _ => None,
                })
                .collect(),
        }
    }

    /// `Worktrees: 3 held of 16, 2/3 indexed, indexing codex-1 40%`.
    fn line(&self) -> StatusLine {
        let mut text = format!(
            "Worktrees: {} held of {}, {}/{} indexed",
            self.held, self.limit, self.indexed, self.total
        );
        for worktree in &self.indexing {
            text.push_str(", indexing ");
            text.push_str(&rift_core::visible(&worktree.name));
            text.push(' ');
            text.push_str(&worktree.percent.to_string());
            text.push('%');
        }
        StatusLine::bare().plain(text)
    }
}

/// The line that says no server runs in the workspace folder named `folder`.
fn not_running_line(folder: &str) -> StatusLine {
    StatusLine::new(Glyph::Idle)
        .text("Rift server is not currently running in ")
        .value(folder)
        .text(".")
}

/// The final component of the workspace folder `root`, or `root` itself when it has none.
pub(super) fn folder_name(root: &Path) -> String {
    std::path::absolute(root)
        .ok()
        .and_then(|path| {
            path.components()
                .next_back()
                .map(|name| name.as_os_str().to_owned())
        })
        .unwrap_or_else(|| root.as_os_str().to_owned())
        .to_string_lossy()
        .into_owned()
}

/// The loopback address a listening line names.
fn address(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

/// What a holder of the election without a lock document lacks, and what helps when it stays so.
const STARTING_TEXT: &str = ": its `server.json`, the file that says how to reach it, is not \
                             there yet. If this stays and no `rift index sync` is running, run \
                             `rift server stop`";

impl Report for ServerOutcome {
    #[expect(
        clippy::only_used_in_recursion,
        reason = "the trait hands every outcome the style; server lines read none"
    )]
    fn lines(&self, style: OutputStyle) -> Vec<StatusLine> {
        match self {
            Self::Listening { port, pid } => vec![
                StatusLine::new(Glyph::Start)
                    .text("rift server listening on ")
                    .value(address(*port))
                    .text(" (pid ")
                    .value(pid.to_string())
                    .text(")"),
            ],
            Self::AlreadyListening { port, pid } => vec![
                StatusLine::new(Glyph::Ok)
                    .text("rift server already listening on ")
                    .value(address(*port))
                    .text(" (pid ")
                    .value(pid.to_string())
                    .text(")"),
            ],
            Self::Starting { pid: Some(pid) } => vec![
                StatusLine::new(Glyph::Wait)
                    .text("rift server starting (pid ")
                    .value(pid.to_string())
                    .text(")")
                    .text(STARTING_TEXT),
            ],
            Self::Starting { pid: None } => vec![
                StatusLine::new(Glyph::Wait)
                    .text("rift server starting")
                    .text(STARTING_TEXT),
            ],
            Self::Stopped => vec![StatusLine::new(Glyph::Stop).text("rift server stopped")],
            Self::NotRunning { folder } => vec![
                not_running_line(folder),
                StatusLine::new(Glyph::Hint)
                    .text("You can start it with ")
                    .command("rift server start")
                    .text("."),
            ],
            Self::NothingToStop { folder } => vec![not_running_line(folder)],
            Self::Serving {
                port,
                pid,
                version,
                worktrees,
                memory_bytes,
                memory_limit_bytes,
            } => {
                let mut lines = vec![
                    StatusLine::new(Glyph::Ok)
                        .text("rift server listening on ")
                        .value(address(*port))
                        .text(" (pid ")
                        .value(pid.to_string())
                        .text(", ")
                        .value(format!("v{version}"))
                        .text(")"),
                ];
                lines.extend(worktrees.as_ref().map(WorktreeStatus::line));
                if let (Some(used), Some(limit)) = (memory_bytes, memory_limit_bytes) {
                    lines.push(
                        StatusLine::bare()
                            .text("Memory: ")
                            .value(crate::style::table_size(*used))
                            .text(" of ")
                            .value(crate::style::table_size(*limit)),
                    );
                }
                lines
            }
            Self::Stale { reason } => vec![
                StatusLine::new(Glyph::Clean)
                    .text("found a stale ")
                    .value(".rift/server.json")
                    .text(format!(
                        " ({}); the next rift mcp or rift server start replaces it",
                        reason.phrase()
                    )),
            ],
            Self::Restarted { stopped, started } => {
                let mut lines = stopped.lines(style);
                lines.extend(started.lines(style));
                lines
            }
        }
    }

    fn json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_default()
    }
}

/// Result and elapsed time for one provider shutdown phase.
#[derive(Debug)]
struct ExportPhaseReport {
    result: Result<(), rift_tracing::ExportShutdownError>,
    elapsed: Duration,
}

/// Runs one `rift server` command against the current directory's
/// workspace.
///
/// A foreground start prints its listening line itself before blocking, and
/// `logs` prints the records it read; both complete with nothing left to
/// print. Every other command completes with its outcome line.
///
/// # Errors
///
/// Returns [`RiftError`] when the asked state was not reached.
pub(super) async fn run(
    command: ServerCommand,
    drain: Option<LogDrain>,
    retention_records: u64,
    export: rift_tracing::OtlpExport,
    output: &Output,
) -> Result<Option<ServerOutcome>, RiftError> {
    let root = Path::new(".");
    match command {
        ServerCommand::Start {
            foreground,
            auth,
            replacement,
            startup_report,
        } => match start_mode(foreground) {
            StartMode::Detached => {
                let _spinner = output.spinner(&starting_line());
                start_detached(root, STOP_POLL_ATTEMPT_COUNT)
                    .await
                    .map(Some)
            }
            StartMode::Foreground => Box::pin(serve_foreground(
                &foreground_root(root)?,
                drain,
                retention_records,
                token_check(auth),
                export,
                output,
                replacement,
            ))
            .await
            .inspect_err(|error| {
                if startup_report && let Some(reason) = rift_mcp::StartupFailure::of(error) {
                    let _ = serde_json::to_writer(std::io::stdout().lock(), &reason);
                }
            })
            .map(|()| None),
        },
        ServerCommand::Stop => stop_for_good(root).await.map(Some),
        ServerCommand::Restart => restart(root, output).await.map(Some),
        ServerCommand::List => {
            let listing = list::list(std::env::home_dir().as_deref()).await;
            output.report("server list", &listing);
            Ok(None)
        }
        ServerCommand::Status => {
            if let ServerPresence::Serving(lock) = probe(root) {
                rift_mcp::request_storage_refusal(&lock, root).await?;
            }
            Ok(Some(status(root).await))
        }
        ServerCommand::Logs {
            follow,
            tail,
            since,
            until,
            level,
            component,
        } => {
            let window = LogsWindow { since, until };
            let query = logs_query(tail, window, level, component.as_deref());
            print_logs(root, &query, tail, &logs_mode(follow), output)
                .await
                .map(|()| None)
        }
    }
}

/// Check the requested worktree before leaving it and the main worktree before
/// reporting a listener, including one that was already running.
pub(super) fn validate_start(root: &Path) -> Result<(), RiftError> {
    rift_server::validate_configuration_file(root)?;
    if let Some(main) = rift_mcp::repository::other_than_main_worktree(root) {
        rift_server::validate_configuration_file(&main)?;
    }
    Ok(())
}

/// The root a foreground server runs in: the root that supplies the settings of a Git
/// repository's server, which this process enters, or `root` outside Git.
///
/// One process serves every worktree of a repository, so it must outlive the worktree it
/// started in: it enters the main worktree, or the common Git folder of a bare repository.
fn foreground_root(root: &Path) -> Result<std::path::PathBuf, RiftError> {
    rift_mcp::repository::accept_repository_location(root)?;
    let Some(serving) = rift_mcp::repository::repository_serving(root) else {
        return Ok(root.to_path_buf());
    };
    let process_root = serving.process_root();
    std::env::set_current_dir(process_root).map_err(|source| {
        errors::mcp::election_storage_failed()
            .operation("enter repository process root")
            .path(process_root)
            .source(source)
            .error()
    })?;
    Ok(serving.authority_root)
}

/// Reports the workspace's lock state without changing it.
///
/// One probe and, for a serving process, one status request for the slots it holds, no
/// mutation: a stale document stays in place for the next `rift mcp` or `rift server start`
/// to replace.
async fn status(root: &Path) -> ServerOutcome {
    let presence = probe(root);
    let held = match &presence {
        ServerPresence::Serving(lock) => rift_mcp::request_status(lock, root).await,
        _ => None,
    };
    outcome(root, presence, held)
}

/// The outcome `presence` names; `held` is the workspace slots the serving process reports.
fn outcome(
    root: &Path,
    presence: ServerPresence,
    held: Option<rift_protocol::lock::ServerStatus>,
) -> ServerOutcome {
    match presence {
        ServerPresence::Serving(lock) => ServerOutcome::Serving {
            port: lock.port,
            pid: lock.pid,
            version: lock.identity.version,
            memory_bytes: held.and_then(|status| status.memory_bytes),
            memory_limit_bytes: held.map(|status| status.memory_limit_bytes),
            worktrees: held
                .and_then(|status| status.held_workspaces)
                .and_then(|held| WorktreeStatus::read(root, lock.server.workspaces, held)),
        },
        ServerPresence::Starting => ServerOutcome::Starting {
            pid: rift_mcp::election_record(&rift_mcp::repository::serving_state_directory(root))
                .map(|record| record.pid),
        },
        ServerPresence::Stale(reason) => ServerOutcome::Stale {
            reason: StaleCause::from(&reason),
        },
        ServerPresence::Absent => ServerOutcome::NotRunning {
            folder: folder_name(root),
        },
    }
}

/// The probe's stale classification as one operator-facing phrase.
/// Why a probe found the workspace's lock state stale, as `--json` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub(crate) enum StaleCause {
    /// `server.json` exists but could not be read.
    DocumentUnreadable,
    /// `server.json` is not a JSON document in the lock's shape.
    DocumentMalformed,
    /// `server.json` parsed but breaks the lock contract.
    DocumentInvalid,
    /// The document validates but no process holds the election lock.
    ElectionUnheld,
    /// The election file exists but its lock state could not be observed.
    ElectionUnobservable,
    /// The holder no longer answers its port and is shutting down.
    PortUnreachable {
        /// The pid the document recorded.
        pid: u32,
    },
}

impl From<&StaleReason> for StaleCause {
    fn from(reason: &StaleReason) -> Self {
        match reason {
            StaleReason::DocumentUnreadable => Self::DocumentUnreadable,
            StaleReason::DocumentMalformed => Self::DocumentMalformed,
            StaleReason::DocumentInvalid(_) => Self::DocumentInvalid,
            StaleReason::ElectionUnheld => Self::ElectionUnheld,
            StaleReason::ElectionUnobservable => Self::ElectionUnobservable,
            StaleReason::PortUnreachable { pid } => Self::PortUnreachable { pid: *pid },
        }
    }
}

impl StaleCause {
    /// The cause as one phrase of the status line.
    fn phrase(self) -> String {
        match self {
            Self::DocumentUnreadable => "the document could not be read".to_owned(),
            Self::DocumentMalformed => "the document is malformed".to_owned(),
            Self::DocumentInvalid => "the document breaks the lock contract".to_owned(),
            Self::ElectionUnheld => "no process holds the election lock".to_owned(),
            Self::ElectionUnobservable => {
                "the election lock state could not be observed".to_owned()
            }
            Self::PortUnreachable { pid } => {
                format!("the server at pid {pid} no longer answers its port and is shutting down")
            }
        }
    }
}

/// Starts a detached server unless one already serves or is starting, and
/// waits for it.
///
/// Repeats are idempotent: an already-serving workspace answers with the
/// running server's address and starts nothing. A workspace whose server
/// another start elected and is still building spawns nothing either: the
/// start waits for that server's document within the window a spawning start
/// waits, answers with its address once it serves, and fails when the window
/// runs out first. Concurrent starts therefore name the same server, whichever
/// of them spawned it. A server that stopped answering its port is on its way
/// out: the start waits for it to release the election, bounded by
/// `stop_attempt_count` probes and the [`poll_window`] they span, before
/// electing a fresh one. The commands pass [`STOP_POLL_ATTEMPT_COUNT`], the
/// probes [`STOP_WAIT_MAX`] spans.
async fn start_detached(root: &Path, stop_attempt_count: u32) -> Result<ServerOutcome, RiftError> {
    rift_mcp::repository::accept_repository_location(root)?;
    let state = rift_mcp::workspace_state_directory(
        root,
        &rift_protocol::identity::SymbolNamespace::Local,
    )?;
    // A stale document keeps its bytes until the elected child scrubs it.
    // Remember them so the wait below never answers with the old document
    // read in the instant the child already holds the election. Read before the
    // probe, so the document another start publishes meanwhile is no leftover.
    let leftover = std::fs::read(rift_mcp::document_path(root)).ok();
    let holder_building = match probe(root) {
        ServerPresence::Serving(lock) => {
            rift_mcp::request_storage_refusal(&lock, root).await?;
            return Ok(ServerOutcome::AlreadyListening {
                port: lock.port,
                pid: lock.pid,
            });
        }
        // A spawn under a held election only loses it.
        ServerPresence::Starting => true,
        ServerPresence::Stale(StaleReason::PortUnreachable { pid }) => {
            await_election_released(root, &mut ProcessExit::open(pid), pid, stop_attempt_count)
                .await?;
            false
        }
        ServerPresence::Stale(_) | ServerPresence::Absent => false,
    };
    // Beside a holder without a document there is no leftover: a running server writes the
    // same bytes again when its document was lost.
    let stale_bytes = leftover.filter(|_| !holder_building);
    let mut spawns = if holder_building {
        StartSpawns::behind_holder()
    } else {
        StartSpawns::default()
    };
    if !holder_building {
        spawns
            .spawn(|| spawn_detached_server(root, &state))
            .map_err(|source| {
                errors::cli::server_spawn_failed()
                    .operation("spawn detached server")
                    .source(source)
                    .error()
            })?;
    }
    await_serving(
        root,
        START_POLL_ATTEMPT_COUNT,
        stale_bytes.as_deref(),
        &mut spawns,
        || spawn_detached_server(root, &state),
    )
    .await
}

/// The refusal for a detached server that could not be spawned.
/// The child a start watches beside the published document.
///
/// [`SpawnedServer`] is the one implementation the CLI runs; a test double
/// stands in for it so the wait's decisions are provable without a process.
trait ChildWatch {
    /// The child's process id.
    fn pid(&self) -> u32;
    /// Whether the child has not exited yet.
    fn is_running(&mut self) -> bool;
}

impl ChildWatch for SpawnedServer {
    fn pid(&self) -> u32 {
        Self::pid(self)
    }

    fn is_running(&mut self) -> bool {
        Self::is_running(self)
    }
}

/// The failure of a start whose server exited before it served: what the server reported, or
/// where to read about it when its stderr names no failure.
fn start_failure(exited: ExitedServer) -> RiftError {
    let ExitedServer { pid, reported } = exited;
    match reported {
        Some(reported) => errors::cli::server_start_refused()
            .pid(pid)
            .reported(reported)
            .error(),
        None => errors::cli::server_start_exited().pid(pid).error(),
    }
}

/// Polls until the workspace serves, bounded by `attempt_count` probes and by
/// the [`poll_window`] they span.
///
/// The caller passes [`START_POLL_ATTEMPT_COUNT`], which derives from
/// [`START_WAIT_MAX`] over the poll interval. A poll that finds the document
/// still byte-equal to `stale_bytes` - the pre-spawn leftover - keeps
/// waiting: the started server always publishes a fresh document (its own
/// pid, token, and port), so the leftover can only mean the child has not
/// published yet.
///
/// `spawns` holds the server this command spawned, when it spawned one, and
/// [`StartSpawns::poll`] weighs its exit against the election each probe
/// finds. A child that lost the election while no process holds it is
/// replaced through `launch`, bounded by
/// [`START_SPAWN_COUNT_MAX`](rift_mcp::START_SPAWN_COUNT_MAX); a child
/// that exited for another reason while no process holds the election ends
/// the wait at once, since nothing is left to publish. A wait that runs out
/// while the child is still running is not a failure: the server this command
/// spawned is coming up, and the outcome says so.
///
/// # Errors
///
/// A wait that runs out with no child of its own running, while another
/// process holds the election without a document, ends in
/// `server_start_unpublished`. Any other wait that runs out ends in
/// `server_start_timed_out`.
async fn await_serving<Spawned>(
    root: &Path,
    attempt_count: u32,
    stale_bytes: Option<&[u8]>,
    spawns: &mut StartSpawns<Spawned>,
    launch: impl FnMut() -> io::Result<Spawned>,
) -> Result<ServerOutcome, RiftError>
where
    Spawned: ChildWatch + StartedServer<Failure = ExitedServer>,
{
    await_serving_with_probe(root, attempt_count, stale_bytes, spawns, launch, |root| {
        std::future::ready(probe(root))
    })
    .await
}

async fn await_serving_with_probe<Spawned, Observation>(
    root: &Path,
    attempt_count: u32,
    stale_bytes: Option<&[u8]>,
    spawns: &mut StartSpawns<Spawned>,
    mut launch: impl FnMut() -> io::Result<Spawned>,
    mut observe: impl FnMut(&Path) -> Observation,
) -> Result<ServerOutcome, RiftError>
where
    Spawned: ChildWatch + StartedServer<Failure = ExitedServer>,
    Observation: std::future::Future<Output = ServerPresence>,
{
    let state = rift_mcp::repository::serving_state_directory(root);
    let started = tokio::time::Instant::now();
    let deadline = started + poll_window(attempt_count);
    let mut probe_count = 0;
    for _ in 0..attempt_count {
        probe_count += 1;
        let presence = observe(root).await;
        let election_held = presence.election_held();
        let serving = match presence {
            ServerPresence::Serving(lock) if !leftover_unscrubbed(root, stale_bytes) => Some(*lock),
            _ => None,
        };
        let election_blocked = election_held
            || (serving.is_none()
                && spawns.can_replace_lost_child()
                && rift_mcp::election_claim_blocked(&state));
        match spawns.poll(serving, election_blocked) {
            SpawnPollOutcome::Ready(lock) => {
                rift_mcp::request_storage_refusal(&lock, root).await?;
                return Ok(ServerOutcome::Listening {
                    port: lock.port,
                    pid: lock.pid,
                });
            }
            SpawnPollOutcome::Failed(exited) => return Err(start_failure(exited)),
            SpawnPollOutcome::ElectionUnheld => spawns.spawn(&mut launch).map_err(|source| {
                errors::cli::server_spawn_failed()
                    .operation("spawn detached server")
                    .source(source)
                    .error()
            })?,
            SpawnPollOutcome::Waiting => {}
        }
        let observed = tokio::time::Instant::now();
        let deadline_reached = observed >= deadline;
        rift_tracing::debug!(
            component = "cli",
            operation = "server.start",
            probe_count,
            attempt_count,
            waited = ?(observed - started),
            window = ?poll_window(attempt_count),
            ?observed,
            ?deadline,
            deadline_reached,
            "server wait probe completed"
        );
        if deadline_reached {
            break;
        }
        tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
    }
    if let Some(child) = spawns.running()
        && child.is_running()
    {
        return Ok(ServerOutcome::Starting {
            pid: Some(child.pid()),
        });
    }
    // A holder that has not published cannot be reached, whether the document is
    // absent or still the pre-spawn leftover it has yet to scrub.
    rift_tracing::debug!(
        component = "cli",
        operation = "server.start",
        probe_count = probe_count + 1,
        waited = ?started.elapsed(),
        ?deadline,
        closing = true,
        "server start closing probe"
    );
    let presence = observe(root).await;
    let holder_unpublished = matches!(presence, ServerPresence::Starting)
        || (presence.election_held() && leftover_unscrubbed(root, stale_bytes));
    if holder_unpublished {
        return errors::cli::server_start_unpublished()
            .waited(START_WAIT_MAX)
            .fail();
    }
    errors::cli::server_start_timed_out()
        .waited(START_WAIT_MAX)
        .fail()
}

/// The elapsed time a poll of `attempt_count` probes at [`PRESENCE_POLL_INTERVAL`]
/// may take: [`STOP_WAIT_MAX`] for [`STOP_POLL_ATTEMPT_COUNT`].
///
/// A poll counts its probes and also stops once this span has passed since it
/// began. A probe is not instant: one that meets a port nothing accepts on
/// spends its whole connect timeout, which on Windows is every refused port,
/// because Winsock retries a refused connect instead of failing it. Counting
/// alone, 100 such probes would run for about a minute against a ten-second
/// bound; the span keeps the bound, and slow probes shorten the count.
fn poll_window(attempt_count: u32) -> Duration {
    PRESENCE_POLL_INTERVAL.saturating_mul(attempt_count)
}

/// Whether the document on disk is still byte-equal to the pre-spawn
/// leftover, so a read of it would answer with the previous holder's facts.
fn leftover_unscrubbed(root: &Path, stale_bytes: Option<&[u8]>) -> bool {
    match (stale_bytes, std::fs::read(rift_mcp::document_path(root))) {
        (Some(stale), Ok(current)) => stale == current.as_slice(),
        _ => false,
    }
}

/// Polls until the named process exits or releases the election, bounded by
/// `attempt_count` probes and by the [`poll_window`] they span. A replacement
/// still building must not extend this wait.
///
/// The caller passes [`STOP_POLL_ATTEMPT_COUNT`], which derives from
/// [`STOP_WAIT_MAX`] over the poll interval; `pid` names the holder in the
/// refusal when it keeps the election past that.
async fn await_election_released(
    root: &Path,
    process: &mut ProcessExit,
    pid: u32,
    attempt_count: u32,
) -> Result<(), RiftError> {
    await_election_released_with_probe(root, process, pid, attempt_count, |root| {
        std::future::ready(probe(root))
    })
    .await
}

async fn await_election_released_with_probe<Observation>(
    root: &Path,
    process: &mut ProcessExit,
    pid: u32,
    attempt_count: u32,
    mut observe: impl FnMut(&Path) -> Observation,
) -> Result<(), RiftError>
where
    Observation: std::future::Future<Output = ServerPresence>,
{
    let started = tokio::time::Instant::now();
    let deadline = started + poll_window(attempt_count);
    for probe_index in 0..attempt_count {
        if process.exited() || !observe(root).await.election_held() {
            return Ok(());
        }
        let observed = tokio::time::Instant::now();
        let deadline_reached = observed >= deadline;
        rift_tracing::debug!(
            component = "cli",
            operation = "server.election",
            probe_count = probe_index + 1,
            attempt_count,
            waited = ?(observed - started),
            window = ?poll_window(attempt_count),
            ?observed,
            ?deadline,
            deadline_reached,
            "server wait probe completed"
        );
        if deadline_reached {
            break;
        }
        tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
    }
    election_unreleased(process, pid)
}

/// Exit of the process named before the stop request. The handle stays bound to that
/// process when another server takes the election or the OS reuses its process id.
#[derive(Debug)]
enum ProcessExit {
    Waiting {
        handle: WaitHandle,
        last_error: Option<io::Error>,
    },
    Exited,
    Unknown(io::Error),
}

impl ProcessExit {
    fn open(pid: u32) -> Self {
        let Ok(pid) = i32::try_from(pid) else {
            return Self::Unknown(io::Error::new(
                io::ErrorKind::InvalidInput,
                "process id exceeds the process handle bound",
            ));
        };
        if pid == 0 {
            return Self::Unknown(io::Error::new(
                io::ErrorKind::InvalidInput,
                "process id must be positive",
            ));
        }
        Self::observed(WaitHandle::open(pid))
    }

    fn observed(result: io::Result<WaitHandle>) -> Self {
        match result {
            Ok(handle) => Self::Waiting {
                handle,
                last_error: None,
            },
            Err(error) if process_absent(&error) => Self::Exited,
            Err(error) => Self::Unknown(error),
        }
    }

    fn exited(&mut self) -> bool {
        match self {
            Self::Exited => true,
            Self::Unknown(_) => false,
            Self::Waiting { handle, last_error } => match handle.wait_timeout(Duration::ZERO) {
                Ok(Some(())) => {
                    *self = Self::Exited;
                    true
                }
                Ok(None) => {
                    *last_error = None;
                    false
                }
                Err(error) => {
                    *last_error = Some(error);
                    false
                }
            },
        }
    }

    fn refusal_detail(&self) -> Option<String> {
        match self {
            Self::Unknown(source)
            | Self::Waiting {
                last_error: Some(source),
                ..
            } => Some(format!("process exit could not be observed: {source}")),
            Self::Exited
            | Self::Waiting {
                last_error: None, ..
            } => None,
        }
    }
}

/// Whether the process `pid` names is known to have exited; `false` while it runs or when
/// its exit cannot be observed.
fn process_gone(pid: u32) -> bool {
    ProcessExit::open(pid).exited()
}

#[cfg(unix)]
fn process_absent(error: &io::Error) -> bool {
    error.raw_os_error().map(nix::errno::Errno::from_raw) == Some(nix::errno::Errno::ESRCH)
}

#[cfg(windows)]
fn process_absent(error: &io::Error) -> bool {
    // OpenProcess uses ERROR_INVALID_PARAMETER for a process id that no longer exists.
    error
        .raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
        == Some(windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER)
}

/// Serves the workspace in this process until interrupted or stopped,
/// under `check`.
///
/// The listening line prints before blocking. Ctrl-C, and SIGTERM on unix,
/// cancel the shutdown token; an authorized stop request and the idle timeout
/// end serving the same way. This is the process that records: the drain
/// writes what the tracing layer queued into the metrics database until the
/// same token stops it.
///
/// The stop runs in one order under [`SERVER_STOP_DEADLINE`]: serving ends and the engines
/// and index supervisor shut down by the later-stage reserves, leaving those reserves when
/// a stage reaches its bound. The index database closes before the log drain's
/// final flush. The metrics database closes before OTLP shutdown. The export stage flushes
/// traces, closes its stage span, shuts down traces and metrics, records each result through
/// logs, then shuts down logs. Export failures do not fail the stop. The server releases
/// the election only after shutdown, by
/// dropping the guard right before the process exits - so a stop the CLI
/// reports as success means the process is leaving. The deadline starts where
/// the stop begins, and each stage takes only what the one before it left of
/// it. Each stage records its name, what it left of the deadline, and its
/// error, and a failed stop leaves with the rendered error on stderr.
///
/// A repository server's drain routes each record to the consumer of the workspace it
/// names. Each workspace stops inside the serving stage `repository workspaces shutdown`:
/// its index database closes, its consumer flushes, and its metrics database
/// closes. After serving, the server stops the routing drain and OTLP export. It has no
/// metrics database of its own, so its later stages keep [`SERVER_EXPORT_STOP_RESERVE`]
/// and [`SERVER_LOG_FLUSH_RESERVE`] before the deadline ([`later_stages_reserve`]).
///
/// A database close runs no checkpoint and syncs no file, so no pending flush
/// holds the process exit; the next open's checkpoint moves the write-ahead log.
/// A close whose thread outlasts its bound ends its stage with the outcome
/// `timeout` and fails nothing: the thread keeps running until it finishes or
/// the process exits. A metrics close ends `timeout` whatever stage the bound
/// passed in, a close still queued behind an earlier command included. An index
/// supervisor still running at its bound is aborted the same way: its stage
/// ends `timeout` with the table of operations in flight and fails nothing, and
/// blocking work it started ends with the process.
async fn serve_foreground(
    root: &Path,
    drain: Option<LogDrain>,
    retention_records: u64,
    check: TokenCheck,
    export: rift_tracing::OtlpExport,
    output: &Output,
    replacement: bool,
) -> Result<(), RiftError> {
    // A detached server's panic reaches its stderr file at best; the hook
    // records it through the same lane every other diagnostic takes.
    install_panic_hook();
    // A stop signal cancels `signalled` and, through it, `shutdown`; the stop cancels
    // `shutdown` alone, so `signalled` still tells a later stop signal from the stop's own.
    let signalled = CancellationToken::new();
    let shutdown = signalled.child_token();
    let selection = rift_mcp::repository::repository_serving(root);
    let repository = selection.is_some();
    // A restart the main worktree's rift.toml asked for starts the replacement there: the
    // folder this server started in may be a linked worktree removed since.
    let replacement_root = selection.as_ref().map_or_else(
        || root.to_path_buf(),
        |selection| selection.authority_root.clone(),
    );
    let replacement_state = rift_mcp::workspace_state_directory(
        &replacement_root,
        &rift_protocol::identity::SymbolNamespace::Local,
    )?;
    // Install the listener before the election so a stop during startup reaches this server.
    let stop_signals = cancel_on_stop_signal(signalled.clone());
    let (log_drain, serving) = if let Some(selection) = selection {
        let log_drain = start_log_drain(drain, None, retention_records);
        let serving = rift_mcp::serve_repository_elected(
            selection,
            shutdown.clone(),
            rift_index::WorkspaceIndexLimits::default(),
            check,
            crate::BUILD_CHECKOUT,
        )
        .await;
        (log_drain, serving)
    } else {
        let claimed = rift_mcp::claim_foreground(root, &shutdown)
            .await
            .map_err(|error| foreground_refused(root, error));
        let guard = std::sync::Arc::new(claimed.inspect_err(|_| stop_signals.abort())?);
        let storage = WorkspaceStorage::open_elected(root, std::sync::Arc::clone(&guard))
            .await
            .map_err(|error| foreground_refused(root, error))
            .inspect_err(|_| stop_signals.abort())?;
        let log_drain = start_log_drain(drain, Some(&storage), retention_records);
        let serving = serve_elected_with_storage(
            root,
            guard,
            shutdown.clone(),
            storage,
            check,
            crate::BUILD_CHECKOUT,
        )
        .await;
        (log_drain, serving)
    };
    let server = match serving {
        Ok(server) => server,
        Err(error) => {
            shutdown.cancel();
            stop_signals.abort();
            stop_log_drain(
                log_drain,
                tokio::time::Instant::now() + SERVER_STOP_DEADLINE,
            )
            .await;
            return foreground_refused(root, error).fail();
        }
    };
    let state_directory = rift_mcp::repository::serving_state_directory(&replacement_root);
    if replacement {
        // A stop asked while neither the replaced server nor this one held the election left
        // its mark. Read after the claim: a later stop finds this server and stops it itself.
        if rift_mcp::stop_marked(&state_directory) {
            shutdown.cancel();
        }
    } else {
        rift_mcp::clear_stop_mark(&state_directory);
    }
    // Listed before it says so: whoever reads Listening finds it in `rift server list`.
    let registered = register_serving(root, repository);
    output.report(
        "server start",
        &ServerOutcome::Listening {
            port: server.port(),
            pid: std::process::id(),
        },
    );
    let server_restart = server.restart();
    // Serving ends by the reserves of the later stages this mode runs, so they keep theirs.
    let (guard, deadline, stopped, mut database) = server
        .stopped_before_database(SERVER_STOP_DEADLINE, later_stages_reserve(repository))
        .await;
    let restart = server_restart.requested();
    // A stopped server leaves the machine's listing first.
    drop(registered);
    shutdown.cancel();
    let flush_deadline = deadline - log_flush_end_reserve(repository);
    let search = database
        .close_search(deadline - later_stages_reserve(repository))
        .await;
    stop_log_drain(log_drain, flush_deadline).await;
    let logs = database
        .close_logs(deadline - SERVER_EXPORT_STOP_RESERVE)
        .await;
    // Export failures do not fail a stop. The log provider exports the earlier phase
    // outcomes; its own shutdown result reaches stderr after the provider closes.
    let _ = stop_export(&export, deadline).await;
    retire_before_exit(guard);
    // A stop signal wins over a restart the main worktree's rift.toml asked for, also one
    // that arrives during the later stages: the listener runs until this decision.
    stop_signals.abort();
    let _ = stop_signals.await;
    if restart && !signalled.is_cancelled() && !rift_mcp::stop_marked(&state_directory) {
        start_replacement(&replacement_root, &replacement_state);
    }
    stopped.and(search).and(logs)
}

/// Starts the server that replaces this one: the main worktree's `rift.toml` changed a
/// setting the server reads when it starts. The new server is detached, so it outlives this
/// process, and retries its claim while this process still holds the retired election.
fn start_replacement(root: &Path, state: &Path) {
    if let Err(error) = spawn_replacement_server(root, state) {
        rift_tracing::error!(
            component = "mcp",
            operation = "server.restart",
            error = %error,
            "the server stopped to restart, and the new server did not start"
        );
    }
}

/// Registers the server serving `root` in the machine's listing, through the lock document
/// it published.
fn register_serving(root: &Path, repository: bool) -> Option<list::Registered> {
    list::register(root, &rift_mcp::document_path(root), repository)
}

/// Starts the log drain of a foreground server: writing into the metrics database of the
/// workspace `storage` opened, or, for a repository server, which opens no `storage`,
/// routing each record to the consumer of the workspace it names.
///
/// A process that built no `drain` records nothing.
fn start_log_drain(
    drain: Option<LogDrain>,
    storage: Option<&WorkspaceStorage>,
    retention_records: u64,
) -> Option<RunningLogDrain> {
    let drain = drain?;
    Some(match storage {
        Some(storage) => RunningLogDrain::spawn(drain, storage.logs(), retention_records),
        None => RunningLogDrain::spawn_routed(drain, retention_records),
    })
}

/// Retires `server.json` and drops this stop's election guard, immediately before the
/// process exits.
///
/// Each database thread holds a clone of the guard until it exits, so a close that
/// ended `timeout` leaves a thread still holding it: the election stays held until the
/// process exits, and the operating system releases the lock then. The document is
/// retired here either way, because the process no longer serves; dropping the last
/// clone retires it again, which finds it gone.
fn retire_before_exit(guard: std::sync::Arc<rift_mcp::ElectionGuard>) {
    guard.retire();
    if std::sync::Arc::strong_count(&guard) > 1 {
        rift_tracing::warn!(
            component = "mcp",
            operation = "server.stop",
            "a database thread still holds the workspace election; it is released when the \
             process exits"
        );
    }
    drop(guard);
}

/// Time the stop keeps after serving for the later stages a server in this mode runs.
///
/// A workspace server (`repository` false) runs the log drain's final flush, the metrics
/// database's close, and the OTLP export, and keeps [`SERVER_LATER_STAGES_RESERVE`]. A
/// repository server opens no workspace storage of its own: its index and
/// metrics databases and its workspace log consumers belong to its workspaces and stop
/// inside the serving stage `repository workspaces shutdown`, so its later stages are the
/// stop of its routing log drain and the OTLP export, and it keeps
/// [`SERVER_EXPORT_STOP_RESERVE`] and [`SERVER_LOG_FLUSH_RESERVE`].
const fn later_stages_reserve(repository: bool) -> Duration {
    if repository {
        SERVER_EXPORT_STOP_RESERVE.saturating_add(SERVER_LOG_FLUSH_RESERVE)
    } else {
        SERVER_LATER_STAGES_RESERVE
    }
}

/// How long before the stop's deadline the `log drain` stage ends in this mode: metrics
/// database close and OTLP shutdown on a workspace server, or OTLP shutdown on a
/// repository server.
const fn log_flush_end_reserve(repository: bool) -> Duration {
    SERVER_EXPORT_STOP_RESERVE.saturating_add(if repository {
        Duration::ZERO
    } else {
        SERVER_DATABASE_STOP_RESERVE
    })
}

/// Sends final spans and metric points and shuts down OTLP by the stop deadline.
///
/// Each phase shares `deadline` and takes only what the previous phase left. The trace
/// flush runs inside the stage span; provider shutdown sends that closed span, and log
/// shutdown sends the phase results. Earlier stages leave `SERVER_EXPORT_STOP_RESERVE`,
/// and export can use any additional time they left.
///
/// The stage records `outcome="ok"` when the export shut down inside `deadline`,
/// `outcome="timeout"` at `warn` when the deadline passed first, as with a collector that
/// accepts and never answers, and `outcome="error"` at `warn` with the SDK's words when the
/// final export failed, as with a refused connection. None fails the stop: the export
/// carries diagnostics only. A process that exports nothing records `ok` at once.
async fn stop_export(
    export: &rift_tracing::OtlpExport,
    deadline: tokio::time::Instant,
) -> Result<(), rift_tracing::ExportShutdownError> {
    stop_export_with(
        deadline,
        |bound| export.flush_traces(bound),
        |bound| export.shutdown_traces_and_metrics(bound),
        |bound| export.shutdown_logs(bound),
    )
    .await
}

async fn stop_export_with<Flush, Shutdown, Logs>(
    deadline: tokio::time::Instant,
    flush_traces: impl FnOnce(tokio::time::Instant) -> Flush,
    shutdown_traces_and_metrics: impl FnOnce(tokio::time::Instant) -> Shutdown,
    shutdown_logs: impl FnOnce(tokio::time::Instant) -> Logs,
) -> Result<(), rift_tracing::ExportShutdownError>
where
    Flush: std::future::Future<Output = Result<(), rift_tracing::ExportShutdownError>>,
    Shutdown: std::future::Future<Output = Result<(), rift_tracing::ExportShutdownError>>,
    Logs: std::future::Future<Output = Result<(), rift_tracing::ExportShutdownError>>,
{
    let flush_started = tokio::time::Instant::now();
    let mut flush = None;
    let stage_result = rift_mcp::stop_stage("otlp export", deadline, async {
        let result = flush_traces(deadline).await;
        let stage_result = match &result {
            Ok(()) | Err(rift_tracing::ExportShutdownError::TimedOut) => Ok(()),
            Err(failed @ rift_tracing::ExportShutdownError::Failed(_)) => {
                errors::mcp::http_serve_failed()
                    .operation("otlp export")
                    .source(io::Error::other(failed.to_string()))
                    .fail()
            }
        };
        flush = Some(result);
        stage_result
    })
    .await;
    let flush = flush.unwrap_or_else(|| match stage_result {
        Err(error) => Err(rift_tracing::ExportShutdownError::Failed(error.to_string())),
        Ok(()) => Err(rift_tracing::ExportShutdownError::Failed(
            "the trace flush returned no result".to_owned(),
        )),
    });
    let flush_report = ExportPhaseReport {
        result: flush,
        elapsed: flush_started.elapsed(),
    };
    record_export_result("traces", &flush_report, deadline);

    let started = tokio::time::Instant::now();
    let traces_and_metrics = shutdown_traces_and_metrics(deadline).await;
    let traces_and_metrics_report = ExportPhaseReport {
        result: traces_and_metrics,
        elapsed: started.elapsed(),
    };
    record_export_result("traces and metrics", &traces_and_metrics_report, deadline);

    let started = tokio::time::Instant::now();
    let logs = shutdown_logs(deadline).await;
    let logs_report = ExportPhaseReport {
        result: logs,
        elapsed: started.elapsed(),
    };
    record_export_result("logs", &logs_report, deadline);
    logs_report.result
}

fn record_export_result(
    phase: &'static str,
    report: &ExportPhaseReport,
    deadline: tokio::time::Instant,
) {
    let elapsed_ms = u64::try_from(report.elapsed.as_millis()).unwrap_or(u64::MAX);
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    match (&report.result, remaining.is_zero()) {
        (Ok(()), false) => rift_tracing::info!(
            component = "mcp",
            operation = "server.stop",
            stage = "otlp export",
            phase,
            outcome = "ok",
            elapsed_ms,
            ?remaining,
            "stop stage ended"
        ),
        (Ok(()), true) | (Err(rift_tracing::ExportShutdownError::TimedOut), _) => {
            rift_tracing::warn!(
                component = "mcp",
                operation = "server.stop",
                stage = "otlp export",
                phase,
                outcome = "timeout",
                elapsed_ms,
                ?remaining,
                "stop stage ended"
            );
        }
        (Err(failed @ rift_tracing::ExportShutdownError::Failed(_)), _) => rift_tracing::warn!(
            component = "mcp",
            operation = "server.stop",
            stage = "otlp export",
            phase,
            outcome = "error",
            elapsed_ms,
            ?remaining,
            %failed,
            "stop stage ended"
        ),
    }
}

/// Stops the diagnostics drain and joins it by `deadline`, as the `log drain` stop stage;
/// answers the records left unwritten when the drain had to be aborted.
///
/// [`RunningLogDrain::stop`] flushes what the drain holds within what the stages before
/// it left of `deadline`, and aborts a drain the metrics database holds past it. The stage
/// records its elapsed time beside the other stages.
async fn stop_log_drain(
    drain: Option<RunningLogDrain>,
    deadline: tokio::time::Instant,
) -> Option<u64> {
    let drain = drain?;
    rift_mcp::stop_stage("log drain", deadline, async {
        Ok(drain.stop(deadline).await)
    })
    .await
    .ok()
    .flatten()
}

/// Cancels `shutdown` when the process receives an interrupt.
///
/// # Cancel safety
///
/// The task ends with the process; dropping it merely stops listening for
/// the interrupt.
async fn cancel_on_interrupt(shutdown: CancellationToken) {
    match tokio::signal::ctrl_c().await {
        Ok(()) => shutdown.cancel(),
        Err(error) => rift_tracing::warn!(component = "cli", %error, "interrupt listener failed"),
    }
}

/// Cancels `shutdown` when the foreground server receives Ctrl-C, SIGTERM or SIGHUP.
///
/// `kill` sends SIGTERM by default, and the signal's default action ends the process at
/// once: no request drains, the log drain never flushes, `server.json` stays behind, and
/// the OTLP export never flushes. Handled like Ctrl-C, it runs the same stop under
/// [`SERVER_STOP_DEADLINE`]. The handlers install when this is called, not when the
/// returned task first runs, so a signal sent once the listening line appears always
/// reaches them. Tokio keeps an installed handler for the rest of the process, so a second
/// signal during the stop does not cut it short; the stop's own deadline bounds it.
///
/// # Cancel safety
///
/// Aborting the returned task stops listening; the handlers stay installed.
#[cfg(unix)]
fn cancel_on_stop_signal(shutdown: CancellationToken) -> tokio::task::JoinHandle<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let installed = signal(SignalKind::interrupt()).and_then(|interrupt| {
        signal(SignalKind::terminate()).and_then(|terminate| {
            signal(SignalKind::hangup()).map(|hangup| (interrupt, terminate, hangup))
        })
    });
    tokio::spawn(async move {
        let (mut interrupt, mut terminate, mut hangup) = match installed {
            Ok(signals) => signals,
            Err(error) => {
                rift_tracing::warn!(component = "cli", %error, "interrupt listener failed");
                return;
            }
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
        }
        shutdown.cancel();
    })
}

/// Cancels `shutdown` when the foreground server receives Ctrl-C.
///
/// Windows has no SIGTERM, so Ctrl-C alone ends serving there.
///
/// # Cancel safety
///
/// Aborting the returned task stops listening for the interrupt.
#[cfg(not(unix))]
fn cancel_on_stop_signal(shutdown: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(cancel_on_interrupt(shutdown))
}

/// Attaches the holder's address facts to a foreground refusal.
fn foreground_refused(root: &Path, error: RiftError) -> RiftError {
    if error.slug() == errors::mcp::election_already_serving::SLUG {
        let (listening, pid, detail) = match read_serving(root) {
            Some(lock) => (
                Some(format!("127.0.0.1:{}", lock.port)),
                Some(lock.pid),
                None,
            ),
            None => (
                None,
                None,
                Some("the holding server has not published its lock document yet"),
            ),
        };
        return errors::cli::server_already_serving()
            .maybe_listening(listening)
            .maybe_pid(pid)
            .maybe_detail(detail)
            .error();
    }
    error
}

/// Runs [`stop`] for a server nobody wants to come back: also a server that restarts itself
/// at this moment, for an edit of `rift.toml`, stays stopped.
async fn stop_for_good(root: &Path) -> Result<ServerOutcome, RiftError> {
    let state_directory = rift_mcp::repository::serving_state_directory(root);
    let own_directory = root.join(rift_core::constants::RIFT_STATE_DIRECTORY);
    let became_repository = own_directory != state_directory;
    if became_repository && rift_mcp::probe_state_directory(&own_directory).election_held() {
        // The server of the folder before `git init` can be on its way to restart in the
        // repository, where nothing made the folder of the mark yet. A folder that cannot be
        // made leaves the stop unmarked, which `mark_stop` reports.
        let _ = std::fs::create_dir_all(&state_directory);
    }
    // Marked before the stop probes, as `mark_stop` asks.
    let mark = rift_mcp::mark_stop(&state_directory);
    let stopped_earlier = became_repository
        && stop_folder_server(root, &own_directory, STOP_POLL_ATTEMPT_COUNT).await?;
    let mut stopped = stop(root, STOP_POLL_ATTEMPT_COUNT).await?;
    if stopped_earlier && matches!(stopped, ServerOutcome::NothingToStop { .. }) {
        stopped = ServerOutcome::Stopped;
    }
    // A stop that failed or was interrupted leaves no mark: its server runs on, and restarts
    // itself as before.
    mark.finish()?;
    Ok(stopped)
}

/// Stops the server that serves `root` from the election in the folder's `own_directory`,
/// although the folder belongs to a Git repository now, and answers whether one served there.
///
/// A repository's server holds that election too, for the worktree, and publishes no document
/// in it, so it is never taken for the folder's server.
///
/// # Errors
///
/// Returns the failures of [`stop`] for a server that does not leave.
async fn stop_folder_server(
    root: &Path,
    own_directory: &Path,
    attempt_count: u32,
) -> Result<bool, RiftError> {
    let ServerPresence::Serving(lock) = rift_mcp::probe_state_directory(own_directory) else {
        return Ok(false);
    };
    let mut process = ProcessExit::open(lock.pid);
    let stopped = match request_stop(&lock).await {
        Err(StopUnanswered::NotOurServer(refusal)) => return Err(refusal),
        Err(StopUnanswered::Unanswered(failure))
            if rift_mcp::probe_state_directory(own_directory).election_held() =>
        {
            Err(failure)
        }
        Ok(()) | Err(StopUnanswered::Unanswered(_)) => {
            await_stopped_with_probe(root, &lock, &mut process, attempt_count, |_| {
                std::future::ready(rift_mcp::probe_state_directory(own_directory))
            })
            .await
        }
    };
    if let Err(unfinished) = stopped {
        end_process(
            own_directory,
            &lock,
            current_executable().as_deref(),
            &mut process,
            unfinished,
        )
        .await?;
    }
    Ok(true)
}

/// Stops the serving server, treating a workspace without one as done.
///
/// A stop always wins over a start or an index build in progress. A server still
/// starting has no port to ask: its election record names its process, which
/// [`stop_starting`] ends. Every path that
/// reports a stop first waits for the original process to exit or release its
/// election, so a reported stop means the process is leaving: the port closes where the stop begins and
/// the election releases where it ends, so a server that stopped answering
/// its port is one step of that wait, never its answer. A stop cuts the requests still open,
/// so a request that fails while the port closes gets the same wait: ending the process
/// there would cut short the stop it runs. A server that refuses the stop request and keeps
/// serving, or outlives the wait, is ended through its process ([`end_process`]), so a
/// connected client or a stuck server cannot fail the stop. `attempt_count`
/// bounds the wait; the commands pass [`STOP_POLL_ATTEMPT_COUNT`], which
/// derives from [`STOP_WAIT_MAX`] over the poll interval.
async fn stop(root: &Path, attempt_count: u32) -> Result<ServerOutcome, RiftError> {
    let state_directory = rift_mcp::repository::serving_state_directory(root);
    let lock = match probe(root) {
        ServerPresence::Serving(lock) => *lock,
        ServerPresence::Starting => {
            return stop_starting(root, &state_directory, attempt_count).await;
        }
        ServerPresence::Stale(StaleReason::PortUnreachable { pid }) => {
            let recorded = recorded_document(&state_directory);
            let mut process = ProcessExit::open(pid);
            if let Err(unreleased) =
                await_election_released(root, &mut process, pid, attempt_count).await
            {
                let Some(recorded) = recorded.filter(|recorded| recorded.pid == pid) else {
                    return Err(unreleased);
                };
                end_process(
                    &state_directory,
                    &recorded,
                    current_executable().as_deref(),
                    &mut process,
                    unreleased,
                )
                .await?;
            }
            return Ok(ServerOutcome::Stopped);
        }
        ServerPresence::Stale(_) => {
            discard_stale_document(root);
            return Ok(ServerOutcome::NothingToStop {
                folder: folder_name(root),
            });
        }
        ServerPresence::Absent => {
            return Ok(ServerOutcome::NothingToStop {
                folder: folder_name(root),
            });
        }
    };
    let mut process = ProcessExit::open(lock.pid);
    let stopped = match request_stop(&lock).await {
        Ok(()) => await_stopped(root, &lock, &mut process, attempt_count).await,
        Err(StopUnanswered::NotOurServer(refusal)) => return Err(refusal),
        Err(StopUnanswered::Unanswered(failure)) if still_serving(root, &lock) => Err(failure),
        // The request met a server that another stop already ends.
        Err(StopUnanswered::Unanswered(_)) => {
            await_stopped(root, &lock, &mut process, attempt_count).await
        }
    };
    if let Err(unfinished) = stopped {
        end_process(
            &state_directory,
            &lock,
            current_executable().as_deref(),
            &mut process,
            unfinished,
        )
        .await?;
    }
    Ok(ServerOutcome::Stopped)
}

/// Whether the server `lock` records still holds its election and accepts connections.
fn still_serving(root: &Path, lock: &ServerLock) -> bool {
    matches!(
        probe(root),
        ServerPresence::Serving(current)
            if current.pid == lock.pid && current.port == lock.port && current.token == lock.token
    )
}

/// Ends a server that holds the election and has published no document yet.
///
/// The election record follows the claim at once; until it reads, the stop polls, and a
/// server that publishes its document meanwhile is stopped over its stop route instead.
/// The recorded process is signalled only while it passes [`is_our_server`] against the
/// second the record was written: on unix a terminate signal runs the server's own stop,
/// which cancels its start and any index build, and a kill follows after
/// [`PROCESS_END_WAIT`]. Its exit releases the election, so a restart's spawn wins it.
/// `attempt_count` bounds the wait for the record. A claim succeeds only once its record is
/// written, so the record reads within that wait; a record naming this process leaves the
/// outcome starting. A record and a document deleted under a running server leave its
/// machine registration, which names the process then.
///
/// # Errors
///
/// Returns `server_holder_unknown` when neither names the process within the wait, or the
/// registered process ended and another still holds the election unnamed, and
/// `server_election_unreleased` when the process fails a check or outlives every signal.
async fn stop_starting(
    root: &Path,
    state_directory: &Path,
    attempt_count: u32,
) -> Result<ServerOutcome, RiftError> {
    let deadline = tokio::time::Instant::now() + poll_window(attempt_count);
    let holder_unknown = || {
        errors::cli::server_holder_unknown()
            .waited(poll_window(attempt_count))
            .error()
    };
    let (record, registered) = loop {
        match probe(root) {
            ServerPresence::Starting => {
                if let Some(record) = rift_mcp::election_record(state_directory) {
                    break (record, false);
                }
            }
            _ => return Box::pin(stop(root, attempt_count)).await,
        }
        if tokio::time::Instant::now() >= deadline {
            let registered = std::env::home_dir()
                .and_then(|home| list::registered_last(&home, state_directory))
                .ok_or_else(holder_unknown)?;
            break (registered, true);
        }
        tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
    };
    if record.pid == std::process::id() {
        // This process holds the election itself and is never its own stop's target.
        return Ok(ServerOutcome::Starting {
            pid: Some(record.pid),
        });
    }
    let written = record
        .written
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mut process = ProcessExit::open(record.pid);
    rift_tracing::info!(
        component = "cli",
        operation = "server.stop",
        pid = record.pid,
        registered,
        "the server has no lock document; ending its process"
    );
    let ended = !matches!(process, ProcessExit::Unknown(_))
        && signal_until_exited(
            record.pid,
            written,
            current_executable().as_deref(),
            &mut process,
        )
        .await;
    if !ended {
        election_unreleased(&process, record.pid)?;
    }
    // A client can start the next server at once; that one is starting or serves.
    if registered
        && matches!(probe(root), ServerPresence::Starting)
        && rift_mcp::election_record(state_directory).is_none()
    {
        return Err(holder_unknown());
    }
    Ok(ServerOutcome::Stopped)
}

/// How long [`end_process`] waits for the process after each signal: the server's own stop,
/// which a terminate signal runs, ends inside [`SERVER_STOP_DEADLINE`].
const PROCESS_END_WAIT: Duration = SERVER_STOP_DEADLINE.saturating_add(Duration::from_secs(1));

/// Ends the process `process` watches when its server did not answer the stop request,
/// outlived the wait for it, or kept the election past it.
///
/// The process is signalled only while every check names it as the server `recorded`
/// describes. A handle that could not bind the process ends the escalation at once. Before
/// the first signal the election in `state_directory` must still be held, its document must
/// still name the recorded pid, port and token, and the process must have started no later
/// than that document was written, to the whole second: a server publishes its document
/// after it starts, so a reused process id fails the check. Before each signal the handle
/// opened before the stop must not have seen the process exit, and its start time must
/// still pass the same check; the handle, not the document, carries the identity once the
/// first signal let the server retire its document. The process exit releases the election.
///
/// On unix a terminate signal runs the server's own stop, and a kill follows when the
/// process is still there after [`PROCESS_END_WAIT`]. On Windows a detached server has no
/// console to receive a polite stop, so the stop request was the polite step and
/// `taskkill /F` ends the process at once.
///
/// # Errors
///
/// Returns `unfinished` when a check fails or the process outlives every signal.
async fn end_process(
    state_directory: &Path,
    recorded: &ServerLock,
    executable: Option<&std::ffi::OsStr>,
    process: &mut ProcessExit,
    unfinished: RiftError,
) -> Result<(), RiftError> {
    if matches!(process, ProcessExit::Unknown(_)) {
        return Err(unfinished);
    }
    let Some(written) = still_recorded(state_directory, recorded) else {
        return Err(unfinished);
    };
    rift_tracing::warn!(
        component = "cli",
        operation = "server.stop",
        pid = recorded.pid,
        error = %unfinished,
        "the server did not leave on its stop request; ending its process"
    );
    if signal_until_exited(recorded.pid, written, executable, process).await {
        Ok(())
    } else {
        Err(unfinished)
    }
}

/// Sends `pid` each of the [`END_STEPS`] while it passes [`is_our_server`] against
/// `written`, waiting [`PROCESS_END_WAIT`] after each for `process` to exit, and answers
/// whether it exited.
async fn signal_until_exited(
    pid: u32,
    written: u64,
    executable: Option<&std::ffi::OsStr>,
    process: &mut ProcessExit,
) -> bool {
    for force in END_STEPS {
        if process.exited() {
            return true;
        }
        if !is_our_server(pid, written, executable) {
            return false;
        }
        send_end_signal(pid, force);
        let deadline = tokio::time::Instant::now() + PROCESS_END_WAIT;
        while tokio::time::Instant::now() < deadline {
            if process.exited() {
                return true;
            }
            tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
        }
    }
    false
}

/// The lock document in `state_directory`, when it reads and parses.
fn recorded_document(state_directory: &Path) -> Option<ServerLock> {
    let path = state_directory.join(SERVER_LOCK_FILE_NAME);
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The second the document in `state_directory` was written, when the election there is
/// still held and the document still names the pid, port and token of `recorded`.
fn still_recorded(state_directory: &Path, recorded: &ServerLock) -> Option<u64> {
    if !rift_mcp::probe_state_directory(state_directory).election_held() {
        return None;
    }
    let path = state_directory.join(SERVER_LOCK_FILE_NAME);
    let written = std::fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let current = recorded_document(state_directory)?;
    (current.pid == recorded.pid
        && current.port == recorded.port
        && current.token == recorded.token)
        .then_some(written)
}

/// The file name of this process's executable, the name a server this CLI started runs as.
fn current_executable() -> Option<std::ffi::OsString> {
    std::env::current_exe()
        .ok()?
        .file_name()
        .map(std::ffi::OsStr::to_owned)
}

/// Whether the process `pid` names is a server this user started from this executable:
/// it started no later than `written`, in whole seconds since the epoch, its executable's
/// file name is `executable` by this system's [`ExecutableNames`], and it runs as the user
/// this process runs as. Any value that cannot be read fails the check.
fn is_our_server(pid: u32, written: u64, executable: Option<&std::ffi::OsStr>) -> bool {
    let Some(executable) = executable else {
        return false;
    };
    let Some(identities) = rift_tracing::process_identities(pid) else {
        return false;
    };
    let process = &identities.process;
    let same_user = process.same_user(&identities.current);
    let same_executable = process
        .executable()
        .is_some_and(|name| ExecutableNames::CURRENT.same(name, executable));
    process.start_time() <= written && same_user && same_executable
}

/// How an operating system names a running process's executable, for comparing it with the
/// name this CLI runs as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecutableNames {
    /// Case-insensitive file names: ASCII case is ignored.
    Windows,
    /// Linux names an executable replaced on disk since the process started `<name> (deleted)`,
    /// as an upgrade of `rift` under a running server leaves it; that suffix is dropped.
    Linux,
    /// Exact file names.
    Other,
}

impl ExecutableNames {
    /// The rules of the system this CLI runs on.
    const CURRENT: Self = if cfg!(windows) {
        Self::Windows
    } else if cfg!(target_os = "linux") {
        Self::Linux
    } else {
        Self::Other
    };

    /// The suffix Linux appends to the executable of a process whose file was replaced.
    const LINUX_DELETED_SUFFIX: &'static str = " (deleted)";

    /// Whether the running process's executable file name `name` names the program
    /// `expected` names.
    fn same(self, name: &std::ffi::OsStr, expected: &std::ffi::OsStr) -> bool {
        match self {
            Self::Windows => name.eq_ignore_ascii_case(expected),
            Self::Linux => {
                name == expected
                    || name
                        .to_str()
                        .and_then(|name| name.strip_suffix(Self::LINUX_DELETED_SUFFIX))
                        .is_some_and(|name| std::ffi::OsStr::new(name) == expected)
            }
            Self::Other => name == expected,
        }
    }
}

/// The steps [`end_process`] takes in order, `true` forcing: terminate, then kill.
#[cfg(unix)]
const END_STEPS: [bool; 2] = [false, true];

/// The one step [`end_process`] takes on Windows: `taskkill /F`.
#[cfg(windows)]
const END_STEPS: [bool; 1] = [true];

/// Sends `pid` a terminate signal, or a kill when `force`. A failed send is left to the
/// wait that follows it.
#[cfg(unix)]
fn send_end_signal(pid: u32, force: bool) {
    use nix::sys::signal::{Signal, kill};
    let signal = if force {
        Signal::SIGKILL
    } else {
        Signal::SIGTERM
    };
    if let Ok(pid) = i32::try_from(pid) {
        let _ = kill(nix::unistd::Pid::from_raw(pid), signal);
    }
}

/// Ends `pid` through `taskkill /F`, run on the blocking pool so no runtime worker waits on
/// it; Windows has only the forced step. The wait that follows observes the outcome.
#[cfg(windows)]
fn send_end_signal(pid: u32, _force: bool) {
    drop(tokio::task::spawn_blocking(move || {
        std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
    }));
}

/// Delivers the authorized stop request, bounded by
/// [`rift_mcp::STOP_REQUEST_TIMEOUT`].
///
/// Two answers mean the stop was delivered: `202`, the server accepting it,
/// and a refused connect, nothing listening on the recorded port because
/// serving has already ended. Neither says the process is gone, so the
/// caller waits for the election either way.
async fn request_stop(lock: &ServerLock) -> Result<(), StopUnanswered> {
    rift_mcp::request_stop(lock)
        .await
        .map_err(|failure| match failure {
            StopRequestFailure::Failed(source) => StopUnanswered::Unanswered(
                errors::cli::server_stop_request_failed()
                    .operation("stop request")
                    .source(source)
                    .error(),
            ),
            StopRequestFailure::Refused(status) => {
                let detail = (status == reqwest::StatusCode::UNAUTHORIZED).then_some(
                    "the recorded bearer token was refused; the lock document may be stale",
                );
                let refusal = errors::cli::server_stop_refused()
                    .status(status.as_u16())
                    .maybe_detail(detail)
                    .error();
                if matches!(
                    status,
                    reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
                ) {
                    StopUnanswered::NotOurServer(refusal)
                } else {
                    StopUnanswered::Unanswered(refusal)
                }
            }
        })
}

/// Why a stop request did not reach the recorded server.
#[derive(Debug)]
enum StopUnanswered {
    /// The recorded port refused the recorded token: whatever listens there is not the
    /// server the document describes, or the document is stale, so nothing is ended.
    NotOurServer(RiftError),
    /// No answer, or an answer other than acceptance or an authorization refusal: the
    /// recorded server may be stuck, and the stop ends its process.
    Unanswered(RiftError),
}

impl From<StopUnanswered> for RiftError {
    fn from(failure: StopUnanswered) -> Self {
        match failure {
            StopUnanswered::NotOurServer(error) | StopUnanswered::Unanswered(error) => error,
        }
    }
}

/// Polls until the stopped server exits or releases the election, bounded by
/// `attempt_count` probes and by the [`poll_window`] they span.
///
/// The caller passes [`STOP_POLL_ATTEMPT_COUNT`], which derives from
/// [`STOP_WAIT_MAX`] over the poll interval. The port closes before the
/// election releases, so a wait on the port alone would let a restart's
/// spawn lose the election to the process it has only just asked to stop. The process
/// handle also proves completion when a replacement takes the election between probes.
async fn await_stopped(
    root: &Path,
    holder: &ServerLock,
    process: &mut ProcessExit,
    attempt_count: u32,
) -> Result<(), RiftError> {
    await_stopped_with_probe(root, holder, process, attempt_count, |root| {
        std::future::ready(probe(root))
    })
    .await
}

async fn await_stopped_with_probe<Observation>(
    root: &Path,
    holder: &ServerLock,
    process: &mut ProcessExit,
    attempt_count: u32,
    mut observe: impl FnMut(&Path) -> Observation,
) -> Result<(), RiftError>
where
    Observation: std::future::Future<Output = ServerPresence>,
{
    let started = tokio::time::Instant::now();
    let deadline = started + poll_window(attempt_count);
    for probe_index in 0..attempt_count {
        if process.exited() || !observe(root).await.election_held() {
            return Ok(());
        }
        let observed = tokio::time::Instant::now();
        let deadline_reached = observed >= deadline;
        rift_tracing::debug!(
            component = "cli",
            operation = "server.stop",
            probe_count = probe_index + 1,
            attempt_count,
            waited = ?(observed - started),
            window = ?poll_window(attempt_count),
            ?observed,
            ?deadline,
            deadline_reached,
            "server wait probe completed"
        );
        if deadline_reached {
            break;
        }
        tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
    }
    stop_timeout(process, holder)
}

/// Removes a stale lock document, best effort.
///
/// A document that cannot be removed stays classified as stale by every
/// probe, so failure is reported, not raised.
fn discard_stale_document(root: &Path) {
    let document_path = rift_mcp::document_path(root);
    match std::fs::remove_file(&document_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => rift_tracing::warn!(
            component = "cli",
            path = %document_path.display(),
            %error,
            "stale server lock document could not be removed"
        ),
    }
}

/// Stops the serving server, then starts a fresh detached one.
async fn restart(root: &Path, output: &Output) -> Result<ServerOutcome, RiftError> {
    let (stopped, started) = restart_then(root, output, |_| {}).await?;
    Ok(ServerOutcome::Restarted {
        stopped: Box::new(stopped),
        started: Box::new(started),
    })
}

/// Stops the server of the workspace at `root`, hands the stop's outcome to `stopped`, then
/// starts a fresh detached server; answers what the stop and the start each reported.
///
/// # Errors
///
/// Returns the stop's refusal, or the start's, when that half did not reach its state.
pub(super) async fn restart_then(
    root: &Path,
    output: &Output,
    stopped: impl FnOnce(&ServerOutcome),
) -> Result<(ServerOutcome, ServerOutcome), RiftError> {
    let stop_outcome = stop(root, STOP_POLL_ATTEMPT_COUNT).await?;
    stopped(&stop_outcome);
    let started = {
        let _spinner = output.spinner(&starting_line());
        start_detached(root, STOP_POLL_ATTEMPT_COUNT).await?
    };
    Ok((stop_outcome, started))
}

/// The spinner line a detached start draws while it waits.
pub(crate) fn starting_line() -> StatusLine {
    StatusLine::new(Glyph::Wait).text("Starting the rift server for this workspace...")
}

/// The window one `rift server logs` run selects.
#[derive(Clone, Copy, Debug, Default)]
struct LogsWindow {
    since: Option<LogsBound>,
    until: Option<LogsBound>,
}

/// The store read one `rift server logs` run issues.
///
/// The page is the `--tail` count, bounded by [`LOG_PAGE_RECORDS_MAX`]; `all`
/// reads a whole page at a time. `--since` and `--until` become absolute bounds here: an
/// age counts back from the one tracing clock reading the query keeps, so every page of one
/// run selects the same window.
fn logs_query(
    tail: TailCount,
    window: LogsWindow,
    level: Option<LogLevel>,
    component: Option<&str>,
) -> LogQuery {
    let limit = match tail {
        TailCount::All => LOG_PAGE_RECORDS_MAX,
        TailCount::Newest(count) => usize::try_from(count).unwrap_or(LOG_PAGE_RECORDS_MAX),
    };
    restricted_query(LogQuery::newest(limit), window, level, component)
}

/// `query` restricted to `level`, `component`, and `window`; an age bound counts back from
/// the clock reading `query` already holds, or else reads the tracing clock.
fn restricted_query(
    mut query: LogQuery,
    window: LogsWindow,
    level: Option<LogLevel>,
    component: Option<&str>,
) -> LogQuery {
    if let Some(level) = level {
        query = query.at_level(level.label());
    }
    if let Some(component) = component {
        query = query.for_component(component);
    }
    if let Some(since) = window.since {
        query = since.since(query);
    }
    if let Some(until) = window.until {
        query = until.until(query);
    }
    query
}

/// Prints this workspace's diagnostics in the order the store writes them.
///
/// The metrics database is read directly, so a workspace whose server has stopped still
/// answers, with no server, no index database, and no valid `rift.toml`. A workspace
/// without a metrics database prints nothing, says so on stderr, and creates no state
/// directory.
///
/// The records print through `rift-tracing`'s [`LogLines`], in UTC: as a stored page, each
/// group padded to its own widths, or, when following, as the live stream stderr prints.
async fn print_logs(
    root: &Path,
    query: &LogQuery,
    tail: TailCount,
    mode: &LogsMode,
    output: &Output,
) -> Result<(), RiftError> {
    let root = root.to_path_buf();
    let reader = tokio::task::spawn_blocking(move || WorkspaceStorage::open_logs(&root))
        .await
        .map_err(|error| {
            errors::cli::server_logs_unavailable()
                .operation("locate recorded logs")
                .detail(error.to_string())
                .error()
        })?;
    let Some(reader) = reader else {
        if output.stderr.format == Format::Human {
            output.write(
                Stream::Stderr,
                &[
                    StatusLine::new(Glyph::Idle).text(NO_RECORDED_LOGS),
                    StatusLine::new(Glyph::Hint)
                        .command("rift server start")
                        .text(" records them."),
                ],
            );
        }
        return Ok(());
    };
    let mut lines = match (output.stdout.format, mode) {
        (Format::Json, _) => LogPrinter::Json,
        (Format::Human, LogsMode::Once) => LogPrinter::Lines(LogLines::stored_page()),
        (Format::Human, LogsMode::Following) => LogPrinter::Lines(LogLines::live_stream()),
    };
    let printed = match tail {
        TailCount::All => print_records_after(&reader, query, 0, &mut lines).await?,
        TailCount::Newest(_) => print_newest_records(&reader, query, &mut lines).await?,
    };
    match mode {
        LogsMode::Once => Ok(()),
        LogsMode::Following => follow_records(&reader, query, printed, &mut lines).await,
    }
}

/// One read of the metrics database on a blocking thread, through a connection of its own.
async fn read_records(
    reader: &LogReader,
    query: LogQuery,
    read: fn(&LogReads, &LogQuery) -> Result<Vec<StoredLogRecord>, RiftError>,
) -> Result<Vec<StoredLogRecord>, RiftError> {
    let reader = reader.clone();
    let records = tokio::task::spawn_blocking(move || read(&reader.connect()?, &query))
        .await
        .map_err(|error| {
            errors::cli::server_logs_unavailable()
                .operation("read recorded logs")
                .detail(error.to_string())
                .error()
        })?;
    records.map_err(|source| {
        errors::cli::server_logs_unavailable()
            .operation("read recorded logs")
            .source(source)
            .error()
    })
}

/// Prints records with identities greater than `after`, in identity order, and
/// returns the greatest identity it printed.
///
/// One read is bounded by the query's own page, itself bounded by
/// [`LOG_PAGE_RECORDS_MAX`]. The loop repeats only while a page comes back
/// full, and the store's retention bounds how many full pages there can be.
async fn print_records_after(
    reader: &LogReader,
    query: &LogQuery,
    after: i64,
    lines: &mut LogPrinter,
) -> Result<i64, RiftError> {
    let mut newest = after;
    loop {
        let page = read_records(reader, query.clone().after(newest), LogReads::following).await?;
        print_page(&page, lines);
        if let Some(last) = page.last() {
            newest = last.identity();
        }
        if page.len() < query.limit() {
            return Ok(newest);
        }
    }
}

/// Prints the last records the query selects in identity order and returns the
/// greatest identity it printed. The read is bounded by the query's own page.
async fn print_newest_records(
    reader: &LogReader,
    query: &LogQuery,
    lines: &mut LogPrinter,
) -> Result<i64, RiftError> {
    let mut records = read_records(reader, query.clone(), LogReads::recent).await?;
    records.reverse();
    print_page(&records, lines);
    Ok(records.last().map_or(0, StoredLogRecord::identity))
}

/// How a logs read prints the records it read.
enum LogPrinter {
    /// As `rift-tracing` lays out a page or a live stream.
    Lines(LogLines),
    /// One JSON object per record, one per line.
    Json,
}

/// One record as `rift server logs --json` prints it.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct LogRecordDocument<'record> {
    /// RFC 3339 instant in UTC, milliseconds kept.
    recorded_at: String,
    level: &'record str,
    target: &'record str,
    component: &'record str,
    operation: &'record str,
    message: &'record str,
    /// The record's remaining fields as the store holds them: a JSON object.
    fields: serde_json::Value,
}

impl<'record> LogRecordDocument<'record> {
    fn of(record: &'record rift_tracing::LogRecord) -> Self {
        let recorded_at = jiff::Timestamp::from_millisecond(record.recorded_at_ms())
            .map_or_else(|_| String::new(), |instant| format!("{instant:.3}"));
        Self {
            recorded_at,
            level: record.level(),
            target: record.target(),
            component: record.component(),
            operation: record.operation(),
            message: record.message(),
            fields: serde_json::from_str(record.fields())
                .unwrap_or_else(|_| serde_json::Value::String(record.fields().to_owned())),
        }
    }
}

/// Prints `page` on stdout as `lines` lays it out.
fn print_page(page: &[StoredLogRecord], lines: &mut LogPrinter) {
    use std::io::Write as _;

    let text = match lines {
        LogPrinter::Lines(lines) => lines.lines(page.iter().map(StoredLogRecord::record)),
        LogPrinter::Json => page.iter().fold(String::new(), |mut text, stored| {
            let document = LogRecordDocument::of(stored.record());
            text.push_str(&serde_json::to_string(&document).unwrap_or_default());
            text.push('\n');
            text
        }),
    };
    // A closed stdout has no reader left to tell.
    let _ = std::io::stdout().lock().write_all(text.as_bytes());
}

/// Prints records as the server writes them, until the operator interrupts.
async fn follow_records(
    reader: &LogReader,
    query: &LogQuery,
    printed: i64,
    lines: &mut LogPrinter,
) -> Result<(), RiftError> {
    let interrupted = CancellationToken::new();
    let interrupt = tokio::spawn(cancel_on_interrupt(interrupted.clone()));
    let followed = follow_until_interrupt(reader, query, printed, &interrupted, lines).await;
    interrupt.abort();
    let _ = interrupt.await;
    followed
}

/// Polls the store until `interrupted` is cancelled, printing each new page.
///
/// The loop has no iteration bound by design: it ends on the operator's
/// interrupt, as `docker logs -f` does. Each iteration reads one page, bounded
/// by the query's own limit.
async fn follow_until_interrupt(
    reader: &LogReader,
    query: &LogQuery,
    printed: i64,
    interrupted: &CancellationToken,
    lines: &mut LogPrinter,
) -> Result<(), RiftError> {
    let mut newest = printed;
    while !interrupted.is_cancelled() {
        newest = print_records_after(reader, query, newest, lines).await?;
        tokio::select! {
            () = interrupted.cancelled() => {}
            () = tokio::time::sleep(LOG_FOLLOW_POLL_INTERVAL) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::future::IntoFuture as _;
    use std::net::Ipv4Addr;
    use std::sync::Arc;

    use super::{
        AuthMode, ChildWatch, ExecutableNames, LogLevel, LogQuery, LogsBound, LogsMode, LogsWindow,
        PRESENCE_POLL_INTERVAL, PROCESS_END_WAIT, ProcessExit, RunningLogDrain,
        SERVER_DATABASE_STOP_RESERVE, SERVER_EXPORT_STOP_RESERVE, SERVER_LOG_FLUSH_RESERVE,
        SERVER_STOP_DEADLINE, START_POLL_ATTEMPT_COUNT, START_WAIT_MAX, STOP_POLL_ATTEMPT_COUNT,
        STOP_WAIT_MAX, ServerOutcome, StaleReason, StartMode, StartSpawns, StartedServer,
        TailCount, TokenCheck, await_election_released, await_election_released_with_probe,
        await_serving, await_serving_with_probe, await_stopped, await_stopped_with_probe,
        current_executable, discard_stale_document, end_process, foreground_refused,
        later_stages_reserve, log_flush_end_reserve, logs_mode, logs_query, print_logs,
        request_stop, restricted_query, start_detached, start_mode, stop, stop_log_drain,
        token_check,
    };
    use rift_error::errors;
    use rift_mcp::{ExitedServer, START_SPAWN_COUNT_MAX, StartExit};
    use rift_protocol::lock::{ProductIdentity, ServerLock, ServerLockViolation};
    use rift_tracing::{
        LOG_BATCH_RECORDS_MAX, LOG_LEVELS, LOG_PAGE_RECORDS_MAX, LogRecord, LogStore,
    };
    use std::path::Path;
    use std::time::Duration;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn both_start_modes_refuse_a_missing_git_directory() -> TestResult {
        let directory = tempfile::tempdir()?;
        let entry = directory.path().join(".git");
        std::fs::write(directory.path().join(".git"), "gitdir: missing\n")?;
        // Holding the folder election keeps the old detached path from spawning a server.
        let _held = rift_mcp::claim(directory.path())?;
        let detached = start_detached(directory.path(), 0)
            .await
            .expect_err("missing repository");
        let foreground = super::foreground_root(directory.path()).expect_err("missing repository");
        for refusal in [detached, foreground] {
            let text = refusal.to_string();
            assert!(text.contains(&entry.display().to_string()), "{text}");
            assert!(text.contains("git worktree repair"), "{text}");
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn log_export_failure_is_recorded_after_provider_shutdown() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let deadline = tokio::time::Instant::now() + SERVER_STOP_DEADLINE;
        let closed = |_| std::future::ready(Ok(()));
        let failure = rift_tracing::ExportShutdownError::Failed("collector refused".to_owned());
        let logs = |_| std::future::ready(Err(failure.clone()));
        let result = super::stop_export_with(deadline, closed, closed, logs).await;
        assert_eq!(result, Err(failure));
        drop(recorder);
        let records = drain.queued_records();
        let stages = records
            .iter()
            .filter(|record| record.message() == "stop stage ended")
            .map(|record| serde_json::from_str::<serde_json::Value>(record.fields()))
            .collect::<Result<Vec<_>, _>>()?;
        let logs = stages
            .iter()
            .find(|fields| fields["phase"] == "logs")
            .ok_or("the log shutdown result is recorded")?;
        assert_eq!(logs["outcome"], "error", "{logs}");
        assert!(
            logs["failed"]
                .as_str()
                .is_some_and(|text| text.contains("collector refused")),
            "{logs}"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn export_without_a_collector_ends_ok() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let export = rift_tracing::OtlpExport::default();
        let deadline = tokio::time::Instant::now() + SERVER_STOP_DEADLINE;
        super::stop_export(&export, deadline).await?;
        assert_eq!(deadline - tokio::time::Instant::now(), SERVER_STOP_DEADLINE);
        drop(recorder);
        let records = drain.queued_records();
        let stages = records
            .iter()
            .filter(|record| record.message() == "stop stage ended")
            .collect::<Vec<_>>();
        assert_eq!(
            stages.len(),
            4,
            "the flush and shutdown results are recorded"
        );
        for stage in stages {
            let fields: serde_json::Value = serde_json::from_str(stage.fields())?;
            assert_eq!(fields["outcome"], "ok", "{fields}");
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_export_uses_one_stop_deadline_for_every_phase() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let deadline = tokio::time::Instant::now() + SERVER_STOP_DEADLINE;
        let held = |bound| async move {
            assert_eq!(bound, deadline, "every phase shares the stop deadline");
            tokio::time::timeout_at(bound, std::future::pending::<()>())
                .await
                .map_err(|_| rift_tracing::ExportShutdownError::TimedOut)
        };
        let closed = |bound| async move {
            assert_eq!(bound, deadline, "later phases get no new budget");
            Ok(())
        };
        super::stop_export_with(deadline, held, closed, closed).await?;
        drop(recorder);
        let records = drain.queued_records();
        let stages = records
            .iter()
            .filter(|record| record.message() == "stop stage ended")
            .collect::<Vec<_>>();
        assert_eq!(
            stages.len(),
            4,
            "the flush and shutdown results are recorded"
        );
        for stage in stages {
            let fields: serde_json::Value = serde_json::from_str(stage.fields())?;
            assert_eq!(fields["outcome"], "timeout", "{fields}");
            assert_eq!(fields["remaining"], "0ns", "{fields}");
        }
        assert_eq!(
            records
                .iter()
                .filter(|record| record.message() == "operations in flight")
                .count(),
            1,
            "the shared deadline publishes the operations in flight once"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn trace_flush_uses_the_remaining_stop_budget() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let deadline = tokio::time::Instant::now() + SERVER_STOP_DEADLINE;
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        let flush = |bound| async move {
            started.send(()).expect("the test observes the export");
            tokio::time::timeout_at(bound, held)
                .await
                .map_err(|_| rift_tracing::ExportShutdownError::TimedOut)?
                .expect("the test releases the export");
            Ok(())
        };
        let shutdown = |bound| async move {
            assert_eq!(
                bound, deadline,
                "provider shutdown shares the stop deadline"
            );
            Ok(())
        };
        let logs = |bound| async move {
            assert_eq!(bound, deadline, "log shutdown shares the stop deadline");
            Ok(())
        };
        let stop = super::stop_export_with(deadline, flush, shutdown, logs);
        let release_export = async move {
            waiting.await.expect("the export started");
            tokio::time::advance(Duration::from_millis(100)).await;
            release
                .send(())
                .expect("the export still has stop time left");
        };
        let (result, ()) = tokio::join!(stop, release_export);
        result?;
        drop(recorder);
        let records = drain.queued_records();
        let stages = records
            .iter()
            .filter(|record| record.message() == "stop stage ended")
            .map(|record| serde_json::from_str::<serde_json::Value>(record.fields()))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            stages.len(),
            4,
            "the flush and shutdown results are recorded"
        );
        for stage in stages {
            assert_eq!(stage["outcome"], "ok", "{stage}");
            assert_eq!(stage["remaining"], "3.9s", "{stage}");
        }
        Ok(())
    }

    /// The outcome of one probe, without asking the server for its slots.
    fn observed(root: &Path) -> ServerOutcome {
        super::outcome(root, super::probe(root), None)
    }

    fn holder() -> ServerLock {
        ServerLock {
            port: 12_345,
            token: "a".repeat(rift_protocol::lock::SERVER_TOKEN_LENGTH),
            pid: 4_242,
            identity: ProductIdentity {
                version: "0.0.11".to_owned(),
            },
            server: rift_protocol::configuration::ServerConfiguration::default(),
            root: None,
            namespace: None,
        }
    }

    /// A holder document naming `port`, for tests that answer on it.
    fn holder_on(port: u16) -> ServerLock {
        ServerLock { port, ..holder() }
    }

    /// A reqwest failure built without any request leaving the process.
    fn request_error() -> reqwest::Error {
        reqwest::Client::new()
            .get("not a url")
            .build()
            .expect_err("an invalid url must fail the request build")
    }

    /// A loopback port nothing listens on: bound to learn the number, then
    /// released.
    fn dead_port() -> TestResult<u16> {
        let (listener, port) = answering_port()?;
        drop(listener);
        Ok(port)
    }

    /// A loopback listener a probe's connect reaches, and the port it holds.
    fn answering_port() -> TestResult<(std::net::TcpListener, u16)> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        Ok((listener, port))
    }

    /// Probes the slow-probe cases allow: a one-second window at the poll interval.
    const SLOW_PROBE_ATTEMPT_COUNT: u32 = 10;
    /// Duration each test observation advances before returning a held election.
    const SLOW_PROBE_COST: std::time::Duration = std::time::Duration::from_millis(300);

    async fn slow_port_probe(
        pid: u32,
        observations: &std::cell::RefCell<Vec<std::time::Duration>>,
        started: tokio::time::Instant,
        wall_started: std::time::Instant,
    ) -> rift_mcp::ServerPresence {
        let logical_start = started.elapsed();
        let wall_start = wall_started.elapsed();
        observations.borrow_mut().push(logical_start);
        let probe_count = observations.borrow().len();
        eprintln!(
            "probe started: probe_count={probe_count}, clock=paused, \
             logical_start={logical_start:?}, wall_start={wall_start:?}, requested={SLOW_PROBE_COST:?}"
        );
        // Advancing the paused clock proves the polling window independently of
        // how long an OS sleep takes (issue #536).
        tokio::time::advance(SLOW_PROBE_COST).await;
        let logical_end = started.elapsed();
        let wall_end = wall_started.elapsed();
        eprintln!(
            "probe completed: probe_count={probe_count}, logical_end={logical_end:?}, \
             logical_cost={:?}, wall_end={wall_end:?}, wall_cost={:?}",
            logical_end.checked_sub(logical_start),
            wall_end.checked_sub(wall_start),
        );
        rift_mcp::ServerPresence::Stale(StaleReason::PortUnreachable { pid })
    }

    /// A stand-in for the spawned server: running until told otherwise, and
    /// then exited the way `exit` names.
    #[derive(Debug)]
    struct FakeChild {
        pid: u32,
        running: bool,
        exit: FakeExit,
    }

    /// How a [`FakeChild`] that is not running ended.
    #[derive(Debug, Clone, Copy)]
    enum FakeExit {
        LostElection,
        Failed,
    }

    impl FakeChild {
        fn running(pid: u32) -> Self {
            Self {
                pid,
                running: true,
                exit: FakeExit::Failed,
            }
        }

        fn exited(pid: u32, exit: FakeExit) -> Self {
            Self {
                pid,
                running: false,
                exit,
            }
        }
    }

    impl ChildWatch for FakeChild {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn is_running(&mut self) -> bool {
            self.running
        }
    }

    impl StartedServer for FakeChild {
        type Failure = ExitedServer;

        fn observed_exit(&mut self) -> Option<StartExit<ExitedServer>> {
            if self.running {
                return None;
            }
            Some(match self.exit {
                FakeExit::LostElection => StartExit::LostElection {
                    stderr: String::new(),
                },
                FakeExit::Failed => StartExit::Failed(ExitedServer {
                    pid: self.pid,
                    reported: None,
                }),
            })
        }
    }

    /// The spawns of a start that spawned `child` first.
    fn spawned(child: FakeChild) -> StartSpawns<FakeChild> {
        let mut spawns = StartSpawns::default();
        spawns
            .spawn(|| Ok(child))
            .expect("a fake child always launches");
        spawns
    }

    /// A launch for a wait that must not spawn again.
    fn no_launch() -> std::io::Result<FakeChild> {
        Err(std::io::Error::other("this wait must not spawn again"))
    }

    #[test]
    fn worktree_status_line_escapes_the_worktree_name() {
        let status = super::WorktreeStatus {
            held: 1,
            limit: 2,
            total: 1,
            indexed: 0,
            indexing: vec![super::IndexingWorktree {
                name: "a\u{1b}[31m\u{202e}b".to_owned(),
                percent: 40,
            }],
        };
        let text = status.line().render(crate::style::OutputStyle::plain());
        assert!(text.contains("a\\u{1b}[31m\\u{202e}b"), "{text}");
        assert!(!text.contains(['\u{1b}', '\u{202e}']));
    }
    #[test]
    fn poll_attempt_counts_derive_from_their_windows() {
        assert_eq!(
            PRESENCE_POLL_INTERVAL * START_POLL_ATTEMPT_COUNT,
            START_WAIT_MAX
        );
        assert_eq!(
            PRESENCE_POLL_INTERVAL * STOP_POLL_ATTEMPT_COUNT,
            STOP_WAIT_MAX
        );
    }

    #[test]
    fn each_mode_reserves_only_the_later_stop_stages_it_runs() {
        // A workspace server keeps time for the log flush, metrics close, and export.
        let workspace = later_stages_reserve(false);
        assert_eq!(
            workspace,
            SERVER_EXPORT_STOP_RESERVE + SERVER_LOG_FLUSH_RESERVE + SERVER_DATABASE_STOP_RESERVE
        );
        assert_eq!(
            log_flush_end_reserve(false),
            SERVER_DATABASE_STOP_RESERVE + SERVER_EXPORT_STOP_RESERVE
        );
        // A repository server runs its routing drain's stop, then the export. Its workspaces
        // close their metrics databases while serving stops.
        let repository = later_stages_reserve(true);
        assert_eq!(
            repository,
            SERVER_EXPORT_STOP_RESERVE + SERVER_LOG_FLUSH_RESERVE
        );
        assert_eq!(log_flush_end_reserve(true), SERVER_EXPORT_STOP_RESERVE);
        assert_eq!(
            workspace.checked_sub(repository),
            Some(SERVER_DATABASE_STOP_RESERVE),
            "a repository server's serving stages gain the close reserve"
        );
        assert_eq!(
            SERVER_STOP_DEADLINE.checked_sub(repository),
            Some(Duration::from_millis(3_000)),
            "a repository server's serving stages keep 3 s of the stop's 4 s"
        );
    }

    #[test]
    fn the_server_stop_deadline_leaves_before_the_cli_gives_up() {
        assert!(
            SERVER_STOP_DEADLINE < STOP_WAIT_MAX,
            "the server-side stop must finish before the CLI's wait: \
             SERVER_STOP_DEADLINE={SERVER_STOP_DEADLINE:?}, STOP_WAIT_MAX={STOP_WAIT_MAX:?}"
        );
    }

    #[test]
    fn foreground_flag_selects_the_mode() {
        assert!(matches!(start_mode(true), StartMode::Foreground));
        assert!(matches!(start_mode(false), StartMode::Detached));
    }

    #[test]
    fn the_auth_flag_selects_the_token_policy() {
        assert_eq!(token_check(AuthMode::Token), TokenCheck::Required);
        assert_eq!(token_check(AuthMode::Skip), TokenCheck::Skipped);
        assert_eq!(AuthMode::default(), AuthMode::Token);
    }

    /// The `log drain` stop stage flushes what the drain holds into the metrics database
    /// and leaves nothing unwritten when it joins by its deadline.
    #[tokio::test]
    async fn a_joined_log_drain_leaves_its_records_written() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let store = Arc::new(
            rift_tracing::LogStore::open(&directory.path().join("metrics"), None)
                .await
                .expect("the metrics database opens"),
        );
        let (recorder, drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("the default filter parses");
        rift_tracing::info!(component = "test", "written by the final flush");
        drop(recorder);
        let running = RunningLogDrain::spawn(drain, Arc::clone(&store), 100);

        let unwritten = stop_log_drain(
            Some(running),
            tokio::time::Instant::now() + SERVER_STOP_DEADLINE,
        )
        .await;

        assert_eq!(unwritten, None, "a joined drain leaves nothing to count");
        let stored = store
            .reader()
            .connect()
            .and_then(|reads| reads.count())
            .expect("the count reads");
        assert_eq!(stored, 1, "the final flush wrote the record");
    }

    /// A repository server's `log drain` stage stops its routing drain after each workspace
    /// consumer flushed what named its workspace: the store holds the record, nothing is
    /// left unwritten, and both stops end well inside the stop's deadline.
    #[tokio::test]
    async fn a_routing_log_drain_stops_after_its_workspace_consumer_flushed() {
        // A named in-memory database shares the writer's rows with a separate reader.
        // The flush reserve measures the two joins without timing a disk sync.
        let path = Path::new("file:routing-log?mode=memory&cache=shared");
        let store = Arc::new(
            rift_tracing::LogStore::open(path, None)
                .await
                .expect("the metrics database opens"),
        );
        let reads = store.reader().connect().expect("the reader opens");
        let (_recorder, drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("the default filter parses");
        let routing = RunningLogDrain::spawn_routed(drain, 100);
        let consumer = RunningLogDrain::for_workspace("/served", Arc::clone(&store))
            .expect("the routing drain starts a consumer");
        rift_tracing::info!(
            component = "test",
            workspace = "/served",
            "written by the consumer's final flush"
        );

        let started = tokio::time::Instant::now();
        let deadline = started + SERVER_STOP_DEADLINE;
        let consumer_unwritten = consumer.stop(deadline - SERVER_LOG_FLUSH_RESERVE).await;
        assert_eq!(consumer_unwritten, None, "the consumer joined");
        assert_eq!(
            reads.count().expect("the count reads"),
            1,
            "the consumer committed its record before the routing drain stopped"
        );
        let routing_unwritten = stop_log_drain(Some(routing), deadline).await;
        assert_eq!(routing_unwritten, None, "the routing drain joined");
        let elapsed = started.elapsed();
        assert!(
            elapsed < SERVER_LOG_FLUSH_RESERVE,
            "both stops ended inside the flush reserve: {elapsed:?}"
        );
        assert_eq!(reads.count().expect("the count reads"), 1);
    }

    /// Every outcome variant, for the checks that walk them all.
    fn every_outcome() -> Vec<ServerOutcome> {
        vec![
            ServerOutcome::Listening { port: 1, pid: 2 },
            ServerOutcome::AlreadyListening { port: 1, pid: 2 },
            ServerOutcome::Starting { pid: Some(2) },
            ServerOutcome::Starting { pid: None },
            ServerOutcome::Stopped,
            ServerOutcome::NotRunning {
                folder: "app".to_owned(),
            },
            ServerOutcome::NothingToStop {
                folder: "app".to_owned(),
            },
            ServerOutcome::Serving {
                port: 1,
                pid: 2,
                version: "0.0.109".to_owned(),
                worktrees: None,
                memory_bytes: None,
                memory_limit_bytes: None,
            },
            ServerOutcome::Stale {
                reason: super::StaleCause::ElectionUnheld,
            },
            ServerOutcome::Restarted {
                stopped: Box::new(ServerOutcome::Stopped),
                started: Box::new(ServerOutcome::Listening { port: 1, pid: 2 }),
            },
        ]
    }

    #[test]
    fn json_outcomes_carry_their_snake_case_tag_and_ascii_alone() {
        use crate::style::Report as _;

        assert_eq!(
            ServerOutcome::Serving {
                port: 41_873,
                pid: 51_234,
                version: "0.0.109".to_owned(),
                worktrees: None,
                memory_bytes: None,
                memory_limit_bytes: None,
            }
            .json(),
            serde_json::json!({
                "outcome": "serving",
                "port": 41_873,
                "pid": 51_234,
                "version": "0.0.109",
            })
        );
        assert_eq!(
            ServerOutcome::NothingToStop {
                folder: "app".to_owned()
            }
            .json(),
            serde_json::json!({ "outcome": "nothing_to_stop" })
        );
        assert_eq!(
            ServerOutcome::Stale {
                reason: super::StaleCause::PortUnreachable { pid: 42 },
            }
            .json(),
            serde_json::json!({
                "outcome": "stale",
                "reason": { "cause": "port_unreachable", "pid": 42 },
            })
        );
        for outcome in every_outcome() {
            let document = outcome.json().to_string();
            assert!(document.is_ascii(), "{document}");
            assert!(document.starts_with("{\"outcome\":"), "{document}");
        }
    }

    #[test]
    fn a_terminal_reads_each_outcome_with_its_glyph_and_roles() {
        use crate::style::{OutputStyle, Report as _};

        let terminal = OutputStyle {
            color: true,
            terminal: true,
            ..OutputStyle::plain()
        };
        let serving = ServerOutcome::Serving {
            port: 41_873,
            pid: 51_234,
            version: "0.0.109".to_owned(),
            worktrees: None,
            memory_bytes: None,
            memory_limit_bytes: None,
        }
        .lines(terminal)[0]
            .render(terminal);
        assert_eq!(
            serving,
            "✅ \u{1b}[32mrift server listening on \u{1b}[0m\u{1b}[1m127.0.0.1:41873\u{1b}[0m\
             \u{1b}[32m (pid \u{1b}[0m\u{1b}[1m51234\u{1b}[0m\u{1b}[32m, \u{1b}[0m\
             \u{1b}[1mv0.0.109\u{1b}[0m\u{1b}[32m)\u{1b}[0m"
        );
        for outcome in every_outcome() {
            for line in outcome.lines(OutputStyle::plain()) {
                assert!(line.glyph().is_some(), "{outcome:?}");
                let plain = line.render(OutputStyle::plain());
                assert!(!plain.contains('\u{1b}'), "{plain}");
            }
        }
    }

    /// The outcome's lines as a pipe reads them.
    fn printed(outcome: &ServerOutcome) -> String {
        use crate::style::{OutputStyle, Report as _};

        outcome
            .lines(OutputStyle::plain())
            .iter()
            .map(|line| line.render(OutputStyle::plain()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn outcomes_print_the_operator_lines() {
        assert_eq!(
            printed(&ServerOutcome::Listening {
                port: 12_345,
                pid: 42
            }),
            "🚀 rift server listening on 127.0.0.1:12345 (pid 42)"
        );
        assert_eq!(
            printed(&ServerOutcome::AlreadyListening {
                port: 12_345,
                pid: 42
            }),
            "✅ rift server already listening on 127.0.0.1:12345 (pid 42)"
        );
        assert_eq!(
            printed(&ServerOutcome::Starting { pid: Some(42) }),
            "⏳ rift server starting (pid 42): its `server.json`, the file that says how to reach \
             it, is not there yet. If this stays and no `rift index sync` is running, run `rift \
             server stop`"
        );
        assert_eq!(
            printed(&ServerOutcome::Starting { pid: None }),
            "⏳ rift server starting: its `server.json`, the file that says how to reach it, is \
             not there yet. If this stays and no `rift index sync` is running, run `rift server \
             stop`"
        );
        assert_eq!(printed(&ServerOutcome::Stopped), "🛑 rift server stopped");
        assert_eq!(
            printed(&ServerOutcome::NotRunning {
                folder: "app".to_owned()
            }),
            "💤 Rift server is not currently running in app.\n\
             💡 You can start it with rift server start."
        );
        assert_eq!(
            printed(&ServerOutcome::NothingToStop {
                folder: "app".to_owned()
            }),
            "💤 Rift server is not currently running in app."
        );
        assert_eq!(
            printed(&ServerOutcome::Restarted {
                stopped: Box::new(ServerOutcome::Stopped),
                started: Box::new(ServerOutcome::Listening {
                    port: 12_346,
                    pid: 43
                }),
            }),
            "🛑 rift server stopped\n🚀 rift server listening on 127.0.0.1:12346 (pid 43)"
        );
        assert_eq!(
            printed(&ServerOutcome::Serving {
                port: 12_345,
                pid: 42,
                version: "0.0.11".to_owned(),
                worktrees: None,
                memory_bytes: None,
                memory_limit_bytes: None,
            }),
            "✅ rift server listening on 127.0.0.1:12345 (pid 42, v0.0.11)"
        );
        assert_eq!(
            printed(&ServerOutcome::Stale {
                reason: super::StaleCause::ElectionUnheld
            }),
            "🧹 found a stale .rift/server.json (no process holds the election lock); \
             the next rift mcp or rift server start replaces it"
        );
    }

    #[test]
    fn stale_reason_phrases_name_each_classification() {
        let cases = [
            (
                StaleReason::DocumentUnreadable,
                "the document could not be read",
            ),
            (StaleReason::DocumentMalformed, "the document is malformed"),
            (
                StaleReason::DocumentInvalid(ServerLockViolation::ProcessIdZero),
                "the document breaks the lock contract",
            ),
            (
                StaleReason::ElectionUnheld,
                "no process holds the election lock",
            ),
            (
                StaleReason::ElectionUnobservable,
                "the election lock state could not be observed",
            ),
            (
                StaleReason::PortUnreachable { pid: 4_242 },
                "the server at pid 4242 no longer answers its port and is shutting down",
            ),
        ];
        for (reason, phrase) in cases {
            assert_eq!(
                super::StaleCause::from(&reason).phrase(),
                phrase,
                "{reason:?}"
            );
        }
    }

    #[test]
    fn status_reports_a_serving_holder() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let (_listener, port) = answering_port()?;
        guard.publish(&holder_on(port))?;
        assert_eq!(
            observed(directory.path()),
            ServerOutcome::Serving {
                port,
                pid: 4_242,
                version: "0.0.11".to_owned(),
                worktrees: None,
                memory_bytes: None,
                memory_limit_bytes: None,
            }
        );
        Ok(())
    }

    #[test]
    fn status_reports_a_building_holder_as_starting() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = rift_mcp::claim(directory.path())?;
        assert_eq!(
            observed(directory.path()),
            ServerOutcome::Starting {
                pid: Some(std::process::id())
            }
        );
        Ok(())
    }

    #[test]
    fn status_reports_a_holder_whose_port_refuses_as_stale() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        guard.publish(&holder_on(dead_port()?))?;
        assert_eq!(
            observed(directory.path()),
            ServerOutcome::Stale {
                reason: super::StaleCause::PortUnreachable { pid: 4_242 }
            }
        );
        Ok(())
    }

    #[test]
    fn status_reports_a_stale_document_and_keeps_it() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state_directory = directory
            .path()
            .join(rift_core::constants::RIFT_STATE_DIRECTORY);
        std::fs::create_dir_all(&state_directory)?;
        let document_path = state_directory.join(rift_protocol::lock::SERVER_LOCK_FILE_NAME);
        std::fs::write(&document_path, serde_json::to_vec(&holder())?)?;
        assert_eq!(
            observed(directory.path()),
            ServerOutcome::Stale {
                reason: super::StaleCause::ElectionUnheld
            }
        );
        assert!(
            document_path.exists(),
            "status never discards the stale document"
        );
        Ok(())
    }

    #[test]
    fn status_reports_an_empty_workspace_as_not_running() {
        let directory = tempfile::tempdir().expect("workspace fixture must build");
        let folder = directory
            .path()
            .file_name()
            .expect("a temporary folder has a name")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            observed(directory.path()),
            ServerOutcome::NotRunning { folder }
        );
    }

    #[test]
    fn server_faults_carry_registry_codes() {
        let lock = holder();
        let cases: Vec<(super::RiftError, &str)> = vec![
            (
                errors::cli::server_already_serving()
                    .listening(format!("127.0.0.1:{}", lock.port))
                    .pid(lock.pid)
                    .error(),
                "rift.cli.server_already_serving",
            ),
            (
                errors::cli::server_spawn_failed()
                    .operation("spawn detached server")
                    .source(std::io::Error::other("fixture"))
                    .error(),
                "rift.cli.server_spawn_failed",
            ),
            (
                errors::cli::server_start_exited().pid(7).error(),
                "rift.cli.server_start_exited",
            ),
            (
                errors::cli::server_start_refused()
                    .pid(7)
                    .reported("port 6 is in use")
                    .error(),
                "rift.cli.server_start_refused",
            ),
            (
                errors::cli::server_start_timed_out()
                    .waited(START_WAIT_MAX)
                    .error(),
                "rift.cli.server_start_timed_out",
            ),
            (
                errors::cli::server_start_unpublished()
                    .waited(START_WAIT_MAX)
                    .error(),
                "rift.cli.server_start_unpublished",
            ),
            (
                errors::cli::server_election_unreleased()
                    .pid(7)
                    .waited(STOP_WAIT_MAX)
                    .error(),
                "rift.cli.server_election_unreleased",
            ),
            (
                errors::cli::server_stop_refused()
                    .status(reqwest::StatusCode::UNAUTHORIZED.as_u16())
                    .detail("the recorded bearer token was refused; the lock document may be stale")
                    .error(),
                "rift.cli.server_stop_refused",
            ),
            (
                errors::cli::server_stop_timed_out()
                    .waited(STOP_WAIT_MAX)
                    .listening(format!("127.0.0.1:{}", lock.port))
                    .pid(lock.pid)
                    .error(),
                "rift.cli.server_stop_timed_out",
            ),
        ];
        for (error, code) in cases {
            assert_eq!(error.slug().as_str(), code, "{error}");
        }
    }

    #[test]
    fn failure_text_names_evidence_and_next_steps() {
        let lock = holder();
        let already = errors::cli::server_already_serving()
            .listening(format!("127.0.0.1:{}", lock.port))
            .pid(lock.pid)
            .error()
            .to_string();
        assert!(already.contains("127.0.0.1:12345"), "{already}");
        assert!(already.contains("pid 4242"), "{already}");
        assert!(already.contains("rift server stop"), "{already}");

        let unpublished = errors::cli::server_already_serving()
            .detail("the holding server has not published its lock document yet")
            .error()
            .to_string();
        assert!(unpublished.contains("has not published"), "{unpublished}");

        let timed_out = errors::cli::server_start_timed_out()
            .waited(START_WAIT_MAX)
            .error()
            .to_string();
        assert!(
            timed_out.contains(&format!("{START_WAIT_MAX:?}")),
            "{timed_out}"
        );
        assert!(timed_out.contains("--foreground"), "{timed_out}");

        let exited_error = errors::cli::server_start_exited().pid(7).error();
        assert_eq!(exited_error.slug(), errors::cli::server_start_exited::SLUG);
        assert!(
            exited_error
                .context()
                .any(|(key, value)| key == "pid" && value == "7"),
            "typed process identifier must remain present: {exited_error:?}"
        );
        let exited = exited_error.to_string();
        assert!(exited.contains("process 7"), "{exited}");
        assert!(exited.contains("exited before publishing"), "{exited}");
        assert!(
            exited.contains(&format!(".rift/{}", rift_mcp::SERVER_STDERR_FILE_NAME)),
            "the action names the stderr file by its one spelling: {exited}"
        );
        assert!(
            exited.contains("rift server logs --level error"),
            "{exited}"
        );
        assert!(exited.contains("linked worktree"), "{exited}");
        assert!(
            exited.contains("rift server start --foreground"),
            "{exited}"
        );
        assert!(
            !exited.contains("binary is runnable"),
            "the registry's shared action is replaced: {exited}"
        );

        let unreleased = errors::cli::server_election_unreleased()
            .pid(7)
            .waited(STOP_WAIT_MAX)
            .error()
            .to_string();
        assert!(unreleased.contains("process 7"), "{unreleased}");
        assert!(
            unreleased.contains("still holds the election"),
            "{unreleased}"
        );
        assert!(unreleased.contains("end the reported pid"), "{unreleased}");

        let unauthorized = errors::cli::server_stop_refused()
            .status(reqwest::StatusCode::UNAUTHORIZED.as_u16())
            .detail("the recorded bearer token was refused; the lock document may be stale")
            .error()
            .to_string();
        assert!(unauthorized.contains("status 401"), "{unauthorized}");
        assert!(unauthorized.contains("stale"), "{unauthorized}");

        let refused = errors::cli::server_stop_refused()
            .status(reqwest::StatusCode::INTERNAL_SERVER_ERROR.as_u16())
            .error()
            .to_string();
        assert!(refused.contains("status 500"), "{refused}");
        assert!(!refused.contains("stale"), "{refused}");

        let stop_timed_out = errors::cli::server_stop_timed_out()
            .waited(STOP_WAIT_MAX)
            .listening(format!("127.0.0.1:{}", lock.port))
            .pid(lock.pid)
            .error()
            .to_string();
        assert!(stop_timed_out.contains("10s"), "{stop_timed_out}");
        assert!(stop_timed_out.contains("pid 4242"), "{stop_timed_out}");
    }

    #[test]
    fn spawn_and_request_failures_keep_their_sources() {
        let spawn = errors::cli::server_spawn_failed()
            .operation("spawn detached server")
            .source(std::io::Error::other("fixture"))
            .error();
        assert!(std::error::Error::source(&spawn).is_some());
        let timeout = errors::cli::server_start_timed_out()
            .waited(START_WAIT_MAX)
            .error();
        assert!(std::error::Error::source(&timeout).is_none());
    }

    #[test]
    fn election_fault_forwards_identity_evidence_and_source() {
        let election = errors::mcp::election_storage_failed()
            .operation("open election file")
            .path(Path::new(".rift/server.lock"))
            .source(std::io::Error::other("disk gone"))
            .error();
        let expected_slug = election.slug();
        let expected_context: Vec<_> = election.context().collect();
        let error = foreground_refused(Path::new("."), election);
        assert_eq!(error.slug(), expected_slug);
        assert_eq!(error.context().collect::<Vec<_>>(), expected_context);
        assert!(
            std::error::Error::source(&error).is_some(),
            "the wrapped election failure must stay on the source chain"
        );
    }

    #[test]
    fn spawn_failure_names_its_operation() {
        let rendered = errors::cli::server_spawn_failed()
            .operation("spawn detached server")
            .source(std::io::Error::other("fixture"))
            .error()
            .to_string();
        assert!(rendered.contains("spawn detached server"), "{rendered}");
    }

    #[test]
    fn stop_request_failure_names_its_operation_and_keeps_its_source() {
        let error = errors::cli::server_stop_request_failed()
            .operation("stop request")
            .source(request_error())
            .error();
        assert_eq!(error.slug(), errors::cli::server_stop_request_failed::SLUG);
        let rendered = error.to_string();
        assert!(rendered.contains("stop request"), "{rendered}");
        assert!(
            std::error::Error::source(&error).is_some(),
            "the request failure must stay on the source chain"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn await_serving_times_out_against_an_empty_workspace() -> TestResult {
        let directory = tempfile::tempdir()?;
        let mut spawns = StartSpawns::<FakeChild>::default();
        let error = await_serving(directory.path(), 1, None, &mut spawns, no_launch)
            .await
            .expect_err("a workspace nobody serves must time the wait out");
        assert_eq!(error.slug(), errors::cli::server_start_timed_out::SLUG);
        Ok(())
    }

    /// Requires a start that failed because no server beside it can be reached.
    fn assert_start_unpublished(start: Result<ServerOutcome, rift_error::RiftError>) {
        let refusal = start.expect_err("a start that reached no server fails");
        assert_eq!(refusal.slug(), errors::cli::server_start_unpublished::SLUG);
    }

    /// The pre-spawn leftover document paired with a held election is not an
    /// answer: the wait holds out for the fresh document the holder
    /// publishes, and returns its facts, not the leftover's.
    #[tokio::test(start_paused = true)]
    async fn await_serving_holds_out_for_the_fresh_document_over_a_leftover() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let (_listener, port) = answering_port()?;
        let leftover = serde_json::to_vec(&holder_on(port))?;
        std::fs::write(rift_mcp::document_path(directory.path()), &leftover)?;
        let fresh = ServerLock {
            pid: 9_999,
            ..holder_on(port)
        };
        let outcome = {
            let publish = async {
                tokio::time::sleep(PRESENCE_POLL_INTERVAL * 2).await;
                guard.publish(&fresh).expect("the holder must publish");
            };
            let mut spawns = StartSpawns::<FakeChild>::default();
            let wait = await_serving(
                directory.path(),
                START_POLL_ATTEMPT_COUNT,
                Some(&leftover),
                &mut spawns,
                no_launch,
            );
            let (outcome, ()) = tokio::join!(wait, publish);
            outcome?
        };
        assert!(
            matches!(outcome, ServerOutcome::Listening { pid: 9_999, .. }),
            "the wait must answer with the published document: {outcome:?}"
        );
        Ok(())
    }

    /// A leftover that never scrubs keeps the wait unanswered to its bound; the held
    /// election behind it means that a process holds the project and none can be reached.
    #[tokio::test(start_paused = true)]
    async fn await_serving_fails_while_the_leftover_stands_under_a_holder() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = rift_mcp::claim(directory.path())?;
        let leftover = serde_json::to_vec(&holder())?;
        std::fs::write(rift_mcp::document_path(directory.path()), &leftover)?;
        let mut spawns = StartSpawns::<FakeChild>::default();
        let wait = await_serving(directory.path(), 2, Some(&leftover), &mut spawns, no_launch);
        assert_start_unpublished(wait.await);
        Ok(())
    }

    /// The child this command spawned is still running when the bound runs out: it is coming
    /// up, and the outcome names it.
    #[tokio::test(start_paused = true)]
    async fn await_serving_reports_the_running_child_as_starting_at_the_bound() -> TestResult {
        let directory = tempfile::tempdir()?;
        let mut spawns = spawned(FakeChild::running(77));
        let outcome = await_serving(directory.path(), 2, None, &mut spawns, no_launch).await?;
        assert_eq!(outcome, ServerOutcome::Starting { pid: Some(77) });
        Ok(())
    }

    /// The child exited and nobody holds the election: nothing is left to publish, so
    /// the wait ends before its bound with the child's pid.
    #[tokio::test(start_paused = true)]
    async fn await_serving_fails_at_once_when_the_child_exited_and_nobody_holds() -> TestResult {
        let directory = tempfile::tempdir()?;
        let mut spawns = spawned(FakeChild::exited(77, FakeExit::Failed));
        let wait = await_serving(
            directory.path(),
            START_POLL_ATTEMPT_COUNT,
            None,
            &mut spawns,
            no_launch,
        );
        let error = wait
            .await
            .expect_err("an exited child under a free election must fail the start");
        assert!(
            error.slug() == errors::cli::server_start_exited::SLUG
                && error
                    .context()
                    .any(|(key, value)| key == "pid" && value == "77"),
            "{error:?}"
        );
        Ok(())
    }

    /// The child exited because another starter holds the election: the wait keeps
    /// polling for that holder's document, and fails at its bound.
    #[tokio::test(start_paused = true)]
    async fn await_serving_waits_for_another_holder_when_the_child_lost() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = rift_mcp::claim(directory.path())?;
        let mut spawns = spawned(FakeChild::exited(77, FakeExit::LostElection));
        let start = await_serving(directory.path(), 2, None, &mut spawns, no_launch).await;
        assert_start_unpublished(start);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn await_serving_replaces_a_lost_child_after_a_shared_lock_releases() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state = directory
            .path()
            .join(rift_core::constants::RIFT_STATE_DIRECTORY);
        std::fs::create_dir(&state)?;
        let shared = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(state.join("server.lock"))?;
        shared.try_lock_shared()?;
        let mut spawns = spawned(FakeChild::exited(77, FakeExit::LostElection));
        let mut launches = 0_u32;
        let launch = || {
            assert!(!rift_mcp::election_claim_blocked(&state));
            launches += 1;
            Ok(FakeChild::running(78))
        };
        let held_rounds = START_SPAWN_COUNT_MAX * 2;
        let release = async {
            tokio::time::sleep(PRESENCE_POLL_INTERVAL * held_rounds).await;
            shared.unlock()
        };
        let wait = await_serving(directory.path(), held_rounds + 3, None, &mut spawns, launch);
        let (outcome, released) = tokio::join!(wait, release);
        released?;
        assert_eq!(outcome?, ServerOutcome::Starting { pid: Some(78) });
        assert_eq!(launches, 1, "one respawn replaces the lost child");
        Ok(())
    }

    /// Every child loses an election nobody holds: the wait spawns until the count is
    /// spent, then waits out its bound and reports the timeout.
    #[tokio::test(start_paused = true)]
    async fn await_serving_stops_spawning_at_the_spawn_count() -> TestResult {
        let directory = tempfile::tempdir()?;
        let mut spawns = spawned(FakeChild::exited(77, FakeExit::LostElection));
        let mut launches = 0_u32;
        let launch = || {
            launches += 1;
            Ok(FakeChild::exited(78, FakeExit::LostElection))
        };
        let wait = await_serving(
            directory.path(),
            START_POLL_ATTEMPT_COUNT,
            None,
            &mut spawns,
            launch,
        );
        let error = wait
            .await
            .expect_err("a start whose every child loses must time the wait out");
        assert_eq!(error.slug(), errors::cli::server_start_timed_out::SLUG);
        assert_eq!(launches, START_SPAWN_COUNT_MAX - 1);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn await_stopped_times_out_while_the_holder_keeps_the_election() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let document = ServerLock {
            pid: std::process::id(),
            ..holder()
        };
        guard.publish(&document)?;
        let mut process = ProcessExit::open(document.pid);
        let error = await_stopped(directory.path(), &document, &mut process, 1)
            .await
            .expect_err("a holder that keeps the election must time the wait out");
        assert!(
            error.slug() == errors::cli::server_stop_timed_out::SLUG,
            "the timeout must carry the holder: {error:?}"
        );
        Ok(())
    }

    #[test]
    #[ignore = "child process used by the process exit tests"]
    fn stopped_process_probe() -> TestResult {
        use std::io::Read as _;
        let mut byte = [0];
        assert_eq!(
            std::io::stdin().read(&mut byte)?,
            0,
            "parent closes fixture input"
        );
        Ok(())
    }

    fn stopped_process_child() -> TestResult<tokio::process::Child> {
        use std::process::Stdio;
        Ok(tokio::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "server::tests::stopped_process_probe",
                "--ignored",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?)
    }

    #[tokio::test]
    async fn stopped_process_does_not_wait_for_a_replacement_election() -> TestResult {
        for serving in [false, true] {
            let directory = tempfile::tempdir()?;
            let mut child = stopped_process_child()?;
            let original = ServerLock {
                pid: child.id().expect("child must still have a process id"),
                ..holder()
            };
            let mut process = ProcessExit::open(original.pid);
            assert!(
                matches!(process, ProcessExit::Waiting { .. }),
                "{process:?}"
            );

            // The old election has released. A replacement keeps it for the whole wait,
            // either before publication or after publishing its own serving document.
            let replacement = rift_mcp::claim(directory.path())?;
            let (listener, port) = answering_port()?;
            if serving {
                replacement.publish(&ServerLock {
                    pid: std::process::id(),
                    ..holder_on(port)
                })?;
            }
            let presence = rift_mcp::probe(directory.path());
            assert!(
                if serving {
                    matches!(presence, rift_mcp::ServerPresence::Serving(_))
                } else {
                    matches!(presence, rift_mcp::ServerPresence::Starting)
                },
                "{presence:?}"
            );

            drop(child.stdin.take());
            // No Child::wait or try_wait occurs before this returns. The process handle
            // must observe exit even while the original child remains unreaped on Unix.
            await_stopped(directory.path(), &original, &mut process, 20).await?;
            assert!(rift_mcp::probe(directory.path()).election_held());
            assert!(child.wait().await?.success());
            drop((replacement, listener));
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn changed_or_missing_document_does_not_prove_process_exit() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let original = ServerLock {
            pid: std::process::id(),
            ..holder()
        };
        let (listener, port) = answering_port()?;
        for document in [None, Some(holder_on(port))] {
            if let Some(document) = document {
                guard.publish(&document)?;
            }
            let error = await_stopped(
                directory.path(),
                &original,
                &mut ProcessExit::open(original.pid),
                1,
            )
            .await
            .expect_err("a live original process and held election must keep waiting");
            assert!(
                error.slug() == errors::cli::server_stop_timed_out::SLUG,
                "{error:?}"
            );
        }
        drop(listener);
        Ok(())
    }

    #[tokio::test]
    async fn already_exited_process_does_not_wait_for_a_building_holder() -> TestResult {
        let directory = tempfile::tempdir()?;
        let mut child = stopped_process_child()?;
        let pid = child.id().expect("child must have a process id");
        drop(child.stdin.take());
        assert!(child.wait().await?.success());
        let _replacement = rift_mcp::claim(directory.path())?;
        let mut process = ProcessExit::open(pid);
        assert!(
            process.exited(),
            "already-exited process must be observed: {process:?}"
        );
        await_election_released(directory.path(), &mut ProcessExit::open(pid), pid, 1).await?;
        assert!(rift_mcp::probe(directory.path()).election_held());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn process_observation_errors_keep_waiting_and_retain_their_cause() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = rift_mcp::claim(directory.path())?;
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::Interrupted,
            std::io::ErrorKind::Other,
        ] {
            let mut process =
                ProcessExit::observed(Err(std::io::Error::new(kind, "process observation failed")));
            let error = await_stopped(directory.path(), &holder(), &mut process, 1)
                .await
                .expect_err("observation failure must not prove process exit");
            assert_eq!(error.slug(), errors::cli::server_stop_timed_out::SLUG);
            assert!(
                error.to_string().contains("process observation failed"),
                "{error}"
            );
        }
        for pid in [0, u32::MAX] {
            assert!(
                !ProcessExit::open(pid).exited(),
                "invalid process id must not prove exit"
            );
        }
        for poll_again in [false, true] {
            let mut process = ProcessExit::open(std::process::id());
            let ProcessExit::Waiting { last_error, .. } = &mut process else {
                panic!("the current process handle must open: {process:?}");
            };
            *last_error = Some(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "process wait interrupted",
            ));
            if poll_again {
                assert!(!process.exited(), "the current process must remain alive");
            }
            let detail = process.refusal_detail();
            assert_eq!(
                detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("process wait interrupted")),
                !poll_again,
                "a successful poll must clear the prior wait failure: {detail:?}"
            );
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn await_election_released_returns_once_the_holder_is_gone() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let pid = std::process::id();
        let error = await_election_released(directory.path(), &mut ProcessExit::open(pid), pid, 1)
            .await
            .expect_err("a held election must time the wait out");
        assert!(
            error.slug() == errors::cli::server_election_unreleased::SLUG
                && error
                    .context()
                    .any(|(key, value)| key == "pid" && value == pid.to_string()),
            "{error:?}"
        );
        drop(guard);
        await_election_released(directory.path(), &mut ProcessExit::open(pid), pid, 1).await?;
        Ok(())
    }

    /// A stop wait with slow probes ends inside its polling window.
    #[tokio::test(start_paused = true)]
    async fn a_stop_wait_ends_at_its_window_when_every_probe_is_slow() -> TestResult {
        let (_trace, _drain) = rift_tracing::ScopedRecorder::builder()
            .capture("debug")
            .install()?;
        let directory = tempfile::tempdir()?;
        let pid = std::process::id();
        let mut process = ProcessExit::open(pid);
        let probe_times = std::cell::RefCell::new(Vec::new());
        let started = tokio::time::Instant::now();
        let wall_started = std::time::Instant::now();
        let result = await_stopped_with_probe(
            directory.path(),
            &holder(),
            &mut process,
            SLOW_PROBE_ATTEMPT_COUNT,
            |_| slow_port_probe(pid, &probe_times, started, wall_started),
        )
        .await;
        eprintln!(
            "wait completed: clock=paused, probe_count={}, logical_elapsed={:?}, wall_elapsed={:?}, result={result:?}",
            probe_times.borrow().len(),
            started.elapsed(),
            wall_started.elapsed(),
        );
        let error = result.expect_err("a held election times the stop wait out");
        assert_eq!(
            *probe_times.borrow(),
            [0, 400, 800].map(std::time::Duration::from_millis),
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(1100));
        assert!(
            error.slug() == errors::cli::server_stop_timed_out::SLUG,
            "{error:?}"
        );
        Ok(())
    }

    /// The wait for a holder to release its election ends at its window under slow probes.
    #[tokio::test(start_paused = true)]
    async fn an_election_wait_ends_at_its_window_when_every_probe_is_slow() -> TestResult {
        let (_trace, _drain) = rift_tracing::ScopedRecorder::builder()
            .capture("debug")
            .install()?;
        let directory = tempfile::tempdir()?;
        let pid = std::process::id();
        let probe_times = std::cell::RefCell::new(Vec::new());
        let started = tokio::time::Instant::now();
        let wall_started = std::time::Instant::now();
        let result = await_election_released_with_probe(
            directory.path(),
            &mut ProcessExit::open(pid),
            pid,
            SLOW_PROBE_ATTEMPT_COUNT,
            |_| slow_port_probe(pid, &probe_times, started, wall_started),
        )
        .await;
        eprintln!(
            "wait completed: clock=paused, probe_count={}, logical_elapsed={:?}, wall_elapsed={:?}, result={result:?}",
            probe_times.borrow().len(),
            started.elapsed(),
            wall_started.elapsed(),
        );
        let error = result.expect_err("a held election times the wait out");
        assert_eq!(
            *probe_times.borrow(),
            [0, 400, 800].map(std::time::Duration::from_millis),
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(1100));
        assert!(
            error.slug() == errors::cli::server_election_unreleased::SLUG,
            "{error:?}"
        );
        Ok(())
    }

    /// The start wait ends at its window under slow probes, and its closing probe is the
    /// one probe it adds past the window.
    #[tokio::test(start_paused = true)]
    async fn a_start_wait_ends_at_its_window_when_every_probe_is_slow() -> TestResult {
        let (_trace, _drain) = rift_tracing::ScopedRecorder::builder()
            .capture("debug")
            .install()?;
        let directory = tempfile::tempdir()?;
        let mut spawns = StartSpawns::<FakeChild>::default();
        let probe_times = std::cell::RefCell::new(Vec::new());
        let started = tokio::time::Instant::now();
        let wall_started = std::time::Instant::now();
        let result = await_serving_with_probe(
            directory.path(),
            SLOW_PROBE_ATTEMPT_COUNT,
            None,
            &mut spawns,
            no_launch,
            |_| slow_port_probe(std::process::id(), &probe_times, started, wall_started),
        )
        .await;
        eprintln!(
            "wait completed: clock=paused, probe_count={}, logical_elapsed={:?}, wall_elapsed={:?}, result={result:?}",
            probe_times.borrow().len(),
            started.elapsed(),
            wall_started.elapsed(),
        );
        let error =
            result.expect_err("a held election whose port does not answer never serves this start");
        assert_eq!(
            *probe_times.borrow(),
            [0, 400, 800, 1100].map(std::time::Duration::from_millis),
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(1400));
        assert!(
            error.slug() == errors::cli::server_start_timed_out::SLUG,
            "{error:?}"
        );
        Ok(())
    }

    /// Records actual blocking probe costs alongside the start wait's deadline decisions.
    #[tokio::test]
    async fn a_start_wait_records_synchronous_probe_costs() -> TestResult {
        let (_trace, _drain) = rift_tracing::ScopedRecorder::builder()
            .capture("debug")
            .install()?;
        let directory = tempfile::tempdir()?;
        let mut spawns = StartSpawns::<FakeChild>::default();
        let mut observations = Vec::new();
        let started = tokio::time::Instant::now();
        let wall_started = std::time::Instant::now();
        let result = await_serving_with_probe(
            directory.path(),
            SLOW_PROBE_ATTEMPT_COUNT,
            None,
            &mut spawns,
            no_launch,
            |_| {
                let logical_start = started.elapsed();
                let wall_start = wall_started.elapsed();
                let probe_count = observations.len() + 1;
                eprintln!(
                    "probe started: probe_count={probe_count}, clock=running, \
                     logical_start={logical_start:?}, wall_start={wall_start:?}, requested={SLOW_PROBE_COST:?}"
                );
                let sleep_started = std::time::Instant::now();
                std::thread::sleep(SLOW_PROBE_COST);
                let sleep_cost = sleep_started.elapsed();
                let logical_end = started.elapsed();
                let wall_end = wall_started.elapsed();
                eprintln!(
                    "probe completed: probe_count={probe_count}, logical_end={logical_end:?}, \
                     logical_cost={:?}, wall_end={wall_end:?}, wall_cost={:?}, sleep_cost={sleep_cost:?}",
                    logical_end.checked_sub(logical_start),
                    wall_end.checked_sub(wall_start),
                );
                observations.push((wall_start, wall_end, sleep_cost));
                std::future::ready(rift_mcp::ServerPresence::Stale(
                    StaleReason::PortUnreachable {
                        pid: std::process::id(),
                    },
                ))
            },
        )
        .await;
        let wall_elapsed = wall_started.elapsed();
        eprintln!(
            "wait completed: clock=running, probe_count={}, logical_elapsed={:?}, \
             wall_elapsed={wall_elapsed:?}, observations={observations:?}, result={result:?}",
            observations.len(),
            started.elapsed(),
        );
        let error =
            result.expect_err("a held election whose port does not answer never serves this start");
        assert_eq!(error.slug(), errors::cli::server_start_timed_out::SLUG);
        assert!((2..=SLOW_PROBE_ATTEMPT_COUNT as usize + 1).contains(&observations.len()));
        // The OS sleep guarantees a minimum cost, not an upper bound. The paused
        // cases prove the deadline; this case retains each real cost and decision.
        let mut previous_end = std::time::Duration::ZERO;
        for (start, end, sleep_cost) in observations {
            assert!(start >= previous_end, "probes must complete in order");
            assert!(
                sleep_cost >= SLOW_PROBE_COST,
                "the sleep must spend its requested cost"
            );
            assert!(end <= wall_elapsed, "the wait must include every probe");
            previous_end = end;
        }
        Ok(())
    }

    /// Probes the start makes of a holder whose port refuses. The clock is paused, but a
    /// probe's connect is not: on Windows each refused connect spends the whole connect
    /// timeout, so the stop window's 100 probes would hold this case for most of a minute.
    const REFUSING_HOLDER_ATTEMPT_COUNT: u32 = 3;

    /// A holder that stopped answering its port is on its way out: the start waits for
    /// it to release the election and refuses with its pid when it keeps the election.
    #[tokio::test(start_paused = true)]
    async fn start_waits_for_a_holder_whose_port_refuses_and_names_it_when_it_stays() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let document = ServerLock {
            pid: std::process::id(),
            ..holder_on(dead_port()?)
        };
        guard.publish(&document)?;
        let error = start_detached(directory.path(), REFUSING_HOLDER_ATTEMPT_COUNT)
            .await
            .expect_err("a holder that keeps the election past the stop window refuses the start");
        let unreleased = error.slug() == errors::cli::server_election_unreleased::SLUG
            && error
                .context()
                .any(|(key, value)| key == "pid" && value == document.pid.to_string());
        assert!(unreleased, "{error:?}");
        drop(guard);
        Ok(())
    }

    /// A holder that has not published yet is a server another start elected, still
    /// building: the start spawns nothing and waits for that server's document, as the
    /// start that spawned it does, then answers with the published address. The start's
    /// first probe runs before the paused clock moves, so it always finds the holder
    /// unpublished.
    #[tokio::test(start_paused = true)]
    async fn start_waits_for_a_building_holder_and_answers_with_its_address() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let (_listener, port) = answering_port()?;
        let published = holder_on(port);
        let publish = async {
            tokio::time::sleep(PRESENCE_POLL_INTERVAL * 2).await;
            guard.publish(&published).expect("the holder must publish");
        };
        let start = start_detached(directory.path(), STOP_POLL_ATTEMPT_COUNT);
        let (outcome, ()) = tokio::join!(start, publish);
        let expected = ServerOutcome::Listening {
            port,
            pid: published.pid,
        };
        assert_eq!(outcome?, expected);
        Ok(())
    }

    /// A holder that publishes nothing within the start window cannot be reached: the start
    /// fails, and only once the whole window has passed.
    #[tokio::test(start_paused = true)]
    async fn start_fails_beside_an_unpublished_holder_once_the_window_runs_out() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = rift_mcp::claim(directory.path())?;
        let began = tokio::time::Instant::now();
        let start = start_detached(directory.path(), STOP_POLL_ATTEMPT_COUNT).await;
        assert_start_unpublished(start);
        let waited = began.elapsed();
        assert!(
            waited >= START_WAIT_MAX,
            "the start must wait the whole start window before answering: waited={waited:?}, \
             start_wait_max={START_WAIT_MAX:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn stop_never_signals_its_own_process_as_a_starting_holder() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = rift_mcp::claim(directory.path())?;
        assert_eq!(
            stop(directory.path(), STOP_POLL_ATTEMPT_COUNT).await?,
            ServerOutcome::Starting {
                pid: Some(std::process::id())
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn stop_refuses_a_starting_holder_it_cannot_name() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = rift_mcp::claim(directory.path())?;
        std::fs::remove_file(directory.path().join(".rift").join("server.pid"))?;
        let refused = stop(directory.path(), 2)
            .await
            .err()
            .ok_or("a holder with no record is no stop target")?;
        assert_eq!(refused.slug(), errors::cli::server_holder_unknown::SLUG);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_leaves_a_starting_record_that_names_another_program() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = rift_mcp::claim(directory.path())?;
        let mut other = std::process::Command::new("sleep").arg("30").spawn()?;
        std::fs::write(
            directory.path().join(".rift").join("server.pid"),
            other.id().to_string(),
        )?;
        let refused = stop(directory.path(), STOP_POLL_ATTEMPT_COUNT).await;
        let running = other.try_wait()?.is_none();
        other.kill()?;
        other.wait()?;
        let error = refused
            .err()
            .ok_or("a record naming another program ends nothing")?;
        assert_eq!(error.slug(), errors::cli::server_election_unreleased::SLUG);
        assert!(running, "the named process was left running");
        Ok(())
    }

    #[test]
    fn foreground_refusal_maps_election_failures() {
        let directory = tempfile::tempdir().expect("workspace fixture must build");
        let already = foreground_refused(
            directory.path(),
            errors::mcp::election_already_serving().error(),
        );
        assert_eq!(already.slug(), errors::cli::server_already_serving::SLUG);
        let storage = errors::mcp::election_storage_failed()
            .operation("open election file")
            .path(directory.path().join(".rift").join("server.lock"))
            .source(std::io::Error::other("disk gone"))
            .error();
        let passed = foreground_refused(directory.path(), storage);
        assert_eq!(passed.slug(), errors::mcp::election_storage_failed::SLUG);
    }

    /// A holder whose port refuses and whose election outlives the wait is ended through
    /// its process: the stop reports success, and the holder exit releases the election.
    #[tokio::test]
    async fn stop_ends_a_dead_port_holder_that_keeps_the_election() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let mut recorded = stopped_process_child()?;
        let holder = ServerLock {
            pid: recorded.id().ok_or("the child has a process id")?,
            ..holder_on(dead_port()?)
        };
        guard.publish(&holder)?;
        assert_eq!(stop(directory.path(), 1).await?, ServerOutcome::Stopped);
        assert!(
            recorded.try_wait()?.is_some(),
            "the recorded process was ended"
        );
        Ok(())
    }

    /// A refused connect delivers the stop: nothing listens on the recorded port, so
    /// serving has already ended and only the election is left to wait on.
    #[tokio::test]
    async fn stop_request_treats_a_refused_connect_as_delivered() -> TestResult {
        request_stop(&holder_on(dead_port()?))
            .await
            .map_err(rift_error::RiftError::from)?;
        Ok(())
    }

    /// The stop reports success once the holder releases the election, even though its
    /// port stopped answering first.
    #[tokio::test]
    async fn stop_reports_stopped_once_the_dead_port_holder_releases_the_election() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        guard.publish(&ServerLock {
            pid: std::process::id(),
            ..holder_on(dead_port()?)
        })?;
        let released = tokio::spawn(async move {
            tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
            drop(guard);
        });
        assert_eq!(
            stop(directory.path(), STOP_POLL_ATTEMPT_COUNT).await?,
            ServerOutcome::Stopped
        );
        released.await?;
        Ok(())
    }

    /// A server that refuses its stop request is ended through its process, on every
    /// platform: the stop ends the recorded process and reports success.
    #[tokio::test]
    async fn stop_ends_a_server_that_refuses_its_stop_request() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let refuser = axum::Router::new().route(
            "/api/stop",
            axum::routing::post(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
        );
        let serving = tokio::spawn(axum::serve(listener, refuser).into_future());
        let mut recorded = stopped_process_child()?;
        guard.publish(&ServerLock {
            pid: recorded.id().ok_or("the child has a process id")?,
            ..holder_on(port)
        })?;
        let outcome = stop(directory.path(), STOP_POLL_ATTEMPT_COUNT).await;
        serving.abort();
        assert_eq!(outcome?, ServerOutcome::Stopped);
        assert!(
            recorded.try_wait()?.is_some(),
            "the recorded process was ended"
        );
        Ok(())
    }

    /// A server that is leaving on another stop closes its port and cuts the request: this
    /// stop waits for the election and leaves the process to its own stop.
    #[tokio::test]
    async fn stop_waits_for_a_server_that_leaves_while_it_is_asked() -> TestResult {
        use tokio::io::AsyncReadExt as _;
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let mut recorded = stopped_process_child()?;
        guard.publish(&ServerLock {
            pid: recorded.id().ok_or("the child has a process id")?,
            ..holder_on(listener.local_addr()?.port())
        })?;
        let leaving = tokio::spawn(async move {
            let mut received = [0; 1024];
            // A probe connects and sends nothing; the stop request is the first to write.
            let request = loop {
                let (mut connection, _) = listener.accept().await?;
                if matches!(connection.read(&mut received).await, Ok(count) if count > 0) {
                    break connection;
                }
            };
            drop(listener);
            drop(request);
            tokio::time::sleep(PRESENCE_POLL_INTERVAL * 3).await;
            drop(guard);
            std::io::Result::Ok(())
        });
        let outcome = stop(directory.path(), STOP_POLL_ATTEMPT_COUNT).await;
        leaving.await??;
        assert_eq!(outcome?, ServerOutcome::Stopped);
        assert!(
            recorded.try_wait()?.is_none(),
            "the leaving process was not ended"
        );
        Ok(())
    }

    /// A refuser answering `401` holds a token the record does not: the stop returns the
    /// refusal and ends nothing.
    #[tokio::test]
    async fn stop_refused_for_its_token_ends_nothing() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let refuser = axum::Router::new().route(
            "/api/stop",
            axum::routing::post(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        );
        let serving = tokio::spawn(axum::serve(listener, refuser).into_future());
        let mut recorded = stopped_process_child()?;
        guard.publish(&ServerLock {
            pid: recorded.id().ok_or("the child has a process id")?,
            ..holder_on(port)
        })?;
        let error = stop(directory.path(), STOP_POLL_ATTEMPT_COUNT)
            .await
            .expect_err("an authorization refusal fails the stop");
        serving.abort();
        assert_eq!(error.slug(), errors::cli::server_stop_refused::SLUG);
        assert!(
            recorded.try_wait()?.is_none(),
            "the recorded process is left running"
        );
        Ok(())
    }

    /// A handle that could not bind the process ends the escalation at once, with the
    /// error that started it.
    #[tokio::test]
    async fn an_unobservable_process_is_not_signalled() -> TestResult {
        let directory = tempfile::tempdir()?;
        let mut process = ProcessExit::observed(Err(std::io::Error::other("not observable")));
        let unfinished = errors::cli::server_stop_refused().status(500_u16).error();
        let started = std::time::Instant::now();
        let error = end_process(
            directory.path(),
            &holder(),
            current_executable().as_deref(),
            &mut process,
            unfinished,
        )
        .await
        .expect_err("an unobservable process is not ended");
        assert_eq!(error.slug(), errors::cli::server_stop_refused::SLUG);
        assert!(started.elapsed() < PROCESS_END_WAIT, "no signal wait ran");
        Ok(())
    }

    /// A recorded pid whose process started after the document was written is another
    /// process that reused the id: it is not signalled.
    #[tokio::test]
    async fn a_process_started_after_its_document_is_not_signalled() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let mut recorded = stopped_process_child()?;
        let lock = ServerLock {
            pid: recorded.id().ok_or("the child has a process id")?,
            ..holder()
        };
        guard.publish(&lock)?;
        let written = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(rift_mcp::document_path(directory.path()))?
            .set_modified(written)?;
        let mut process = ProcessExit::open(lock.pid);
        let unfinished = errors::cli::server_stop_refused().status(500_u16).error();
        let state_directory = directory
            .path()
            .join(rift_core::constants::RIFT_STATE_DIRECTORY);
        let error = end_process(
            &state_directory,
            &lock,
            current_executable().as_deref(),
            &mut process,
            unfinished,
        )
        .await
        .expect_err("a process younger than its document is not ended");
        assert_eq!(error.slug(), errors::cli::server_stop_refused::SLUG);
        assert!(
            recorded.try_wait()?.is_none(),
            "the recorded process is left running"
        );
        Ok(())
    }

    /// A recorded pid whose process runs another executable than this one is not a server
    /// this CLI started: it is not signalled, though its document is fresh.
    #[tokio::test]
    async fn a_process_of_another_executable_is_not_signalled() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = rift_mcp::claim(directory.path())?;
        let mut recorded = tokio::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let lock = ServerLock {
            pid: recorded.id().ok_or("the child has a process id")?,
            ..holder()
        };
        guard.publish(&lock)?;
        let mut process = ProcessExit::open(lock.pid);
        let unfinished = errors::cli::server_stop_refused().status(500_u16).error();
        let state_directory = directory
            .path()
            .join(rift_core::constants::RIFT_STATE_DIRECTORY);
        let error = end_process(
            &state_directory,
            &lock,
            current_executable().as_deref(),
            &mut process,
            unfinished,
        )
        .await
        .expect_err("a process of another executable is not ended");
        assert_eq!(error.slug(), errors::cli::server_stop_refused::SLUG);
        assert!(
            recorded.try_wait()?.is_none(),
            "the recorded process is left running"
        );
        Ok(())
    }

    /// A replaced executable keeps its name on Linux only, and no rule widens past it.
    #[test]
    fn executable_names_compare_by_each_systems_rules() {
        use std::ffi::OsStr;
        let same = |rules: ExecutableNames, name: &str, expected: &str| {
            rules.same(OsStr::new(name), OsStr::new(expected))
        };
        assert!(same(ExecutableNames::Linux, "rift", "rift"));
        assert!(same(ExecutableNames::Linux, "rift (deleted)", "rift"));
        assert!(!same(ExecutableNames::Linux, "sh (deleted)", "rift"));
        assert!(!same(
            ExecutableNames::Linux,
            "rift (deleted) (deleted)",
            "rift"
        ));
        assert!(!same(ExecutableNames::Linux, "rift(deleted)", "rift"));
        assert!(!same(ExecutableNames::Linux, "RIFT", "rift"));
        assert!(!same(ExecutableNames::Other, "rift (deleted)", "rift"));
        assert!(same(ExecutableNames::Other, "rift", "rift"));
        assert!(!same(
            ExecutableNames::Windows,
            "rift.exe (deleted)",
            "rift.exe"
        ));
        assert!(same(ExecutableNames::Windows, "RIFT.EXE", "rift.exe"));
    }

    #[test]
    fn discard_stale_document_tolerates_a_missing_document() {
        let directory = tempfile::tempdir().expect("workspace fixture must build");
        discard_stale_document(directory.path());
    }

    #[test]
    fn discard_stale_document_reports_an_unremovable_document() -> TestResult {
        let directory = tempfile::tempdir()?;
        let document_path = directory
            .path()
            .join(rift_core::constants::RIFT_STATE_DIRECTORY)
            .join(rift_protocol::lock::SERVER_LOCK_FILE_NAME);
        std::fs::create_dir_all(&document_path)?;
        discard_stale_document(directory.path());
        assert!(
            document_path.exists(),
            "a directory survives the best-effort removal"
        );
        Ok(())
    }

    /// A log store on a temporary metrics database, for the reads these cases drive.
    async fn log_store(directory: &tempfile::TempDir) -> TestResult<LogStore> {
        Ok(LogStore::open(&directory.path().join("metrics"), None).await?)
    }

    #[test]
    fn tail_counts_parse_all_and_positive_integers() {
        assert_eq!("all".parse::<TailCount>(), Ok(TailCount::All));
        assert_eq!("5".parse::<TailCount>(), Ok(TailCount::Newest(5)));
        for refused in ["0", "-1", "twenty", "", "5 ", "all "] {
            let refusal = refused
                .parse::<TailCount>()
                .expect_err("only `all` and a positive integer are accepted");
            assert!(refusal.contains("positive integer"), "{refusal}");
            assert!(refusal.contains(refused), "{refusal}");
        }
    }

    #[test]
    fn every_level_label_is_a_spelling_the_store_holds() {
        let variants = <LogLevel as clap::ValueEnum>::value_variants();
        let labels: Vec<&str> = variants.iter().map(|level| level.label()).collect();

        assert_eq!(labels, LOG_LEVELS);
        for level in variants {
            let value = clap::ValueEnum::to_possible_value(level)
                .expect("every level is a selectable value");
            assert_eq!(value.get_name(), level.label());
        }
    }

    #[test]
    fn the_follow_flag_selects_the_mode() {
        assert!(matches!(logs_mode(true), LogsMode::Following));
        assert!(matches!(logs_mode(false), LogsMode::Once));
    }

    #[test]
    fn a_logs_query_carries_its_tail_level_and_component() {
        let query = logs_query(
            TailCount::Newest(20),
            LogsWindow::default(),
            Some(LogLevel::Warn),
            Some("index"),
        );

        assert_eq!(query.limit(), 20);
        assert_eq!(query.level(), Some("warn"));
        assert_eq!(query.component(), Some("index"));
        assert_eq!(
            logs_query(TailCount::All, LogsWindow::default(), None, None).limit(),
            LOG_PAGE_RECORDS_MAX
        );
    }

    /// The tracing clock's reading, in milliseconds since the Unix epoch, every age cutoff
    /// of the logs tests counts back from.
    const CLOCK_MS: i64 = 10_000_000;

    /// A logs read as `rift server logs` builds it, with the tracing clock fixed at
    /// [`CLOCK_MS`].
    fn logs_query_at_fixed_clock(window: LogsWindow) -> LogQuery {
        restricted_query(
            LogQuery::newest(LOG_PAGE_RECORDS_MAX).at_clock_ms(CLOCK_MS),
            window,
            None,
            None,
        )
    }

    /// An `info` record of `index.build` at `recorded_at_ms` carrying `message`.
    fn build_record(recorded_at_ms: i64, message: &str) -> LogRecord {
        LogRecord::new(
            recorded_at_ms,
            "info",
            "rift_mcp::server",
            "index",
            "index.build",
            message,
            "{}",
        )
    }

    /// The messages of `records`, in the order read.
    fn messages(records: &[rift_tracing::StoredLogRecord]) -> Vec<String> {
        records
            .iter()
            .map(|stored| stored.record().message().to_owned())
            .collect()
    }

    /// `--since 10m` selects `recorded_at >= clock - 600_000`: a record at the cutoff is
    /// answered, one a millisecond before it is not.
    #[tokio::test]
    async fn a_logs_since_age_includes_its_cutoff_and_excludes_one_millisecond_before() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        let store = log_store(&directory).await?;
        let cutoff = CLOCK_MS - 600_000;
        store
            .append(
                [
                    build_record(cutoff - 1, "outside"),
                    build_record(cutoff, "at cutoff"),
                    build_record(cutoff + 1, "inside"),
                ],
                1_000,
            )
            .await?;
        let since = rift_protocol::configuration::Duration::parse("10m")?;
        assert_eq!(since.milliseconds(), 600_000);
        assert!(rift_protocol::configuration::Duration::parse("10").is_err());

        let window = LogsWindow {
            since: Some(LogsBound::Age(since)),
            ..LogsWindow::default()
        };
        let read = store
            .reader()
            .connect()?
            .following(&logs_query_at_fixed_clock(window))?;

        assert_eq!(messages(&read), ["at cutoff", "inside"]);
        Ok(())
    }

    /// `--until 30m` selects `recorded_at < clock - 1_800_000`: a record at the cutoff is
    /// not answered, one a millisecond before it is.
    #[tokio::test]
    async fn a_logs_until_age_excludes_its_cutoff_and_includes_one_millisecond_before() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        let store = log_store(&directory).await?;
        let cutoff = CLOCK_MS - 1_800_000;
        store
            .append(
                [
                    build_record(cutoff - 1, "inside"),
                    build_record(cutoff, "at cutoff"),
                    build_record(cutoff + 1, "outside"),
                ],
                1_000,
            )
            .await?;
        let window = LogsWindow {
            until: Some(LogsBound::parse("30m")?),
            ..LogsWindow::default()
        };
        let read = store
            .reader()
            .connect()?
            .following(&logs_query_at_fixed_clock(window))?;

        assert_eq!(messages(&read), ["inside"]);
        Ok(())
    }

    /// `--since 2h --until 30m` counts both ages back from one clock reading: the window is
    /// `clock - 7_200_000 <= recorded_at < clock - 1_800_000`, exact at both ends.
    #[tokio::test]
    async fn a_logs_since_and_until_age_select_the_window_between_them() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = log_store(&directory).await?;
        let since = CLOCK_MS - 7_200_000;
        let until = CLOCK_MS - 1_800_000;
        store
            .append(
                [
                    build_record(since - 1, "before since"),
                    build_record(since, "at since"),
                    build_record(until - 1, "before until"),
                    build_record(until, "at until"),
                ],
                1_000,
            )
            .await?;
        let window = LogsWindow {
            since: Some(LogsBound::parse("2h")?),
            until: Some(LogsBound::parse("30m")?),
        };

        let read = store
            .reader()
            .connect()?
            .following(&logs_query_at_fixed_clock(window))?;

        assert_eq!(messages(&read), ["at since", "before until"]);
        Ok(())
    }

    /// A follow read takes each later page with `after`, and the age cutoff the query
    /// resolved when it was built still holds: a record appended after the first page, one
    /// millisecond before the cutoff, stays out; one at the cutoff prints.
    #[tokio::test]
    async fn a_logs_follow_page_keeps_the_age_cutoff_of_its_query() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = log_store(&directory).await?;
        let cutoff = CLOCK_MS - 600_000;
        store
            .append([build_record(cutoff + 1, "first")], 1_000)
            .await?;
        let window = LogsWindow {
            since: Some(LogsBound::parse("10m")?),
            ..LogsWindow::default()
        };
        let query = logs_query_at_fixed_clock(window);
        let reads = store.reader().connect()?;
        let first = reads.following(&query)?;
        assert_eq!(messages(&first), ["first"]);
        let newest = first
            .last()
            .map_or(0, rift_tracing::StoredLogRecord::identity);

        store
            .append(
                [
                    build_record(cutoff - 1, "late but old"),
                    build_record(cutoff, "late"),
                ],
                1_000,
            )
            .await?;
        let next = reads.following(&query.clone().after(newest))?;

        assert_eq!(messages(&next), ["late"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_logs_until_instant_selects_records_before_its_bound() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = log_store(&directory).await?;
        let started = 1_759_600_000_000;
        store
            .append(
                [
                    build_record(started - 1, "before"),
                    build_record(started, "first"),
                    build_record(started + 999, "last"),
                    build_record(started + 1_000, "after"),
                ],
                1_000,
            )
            .await?;
        let window = LogsWindow {
            since: Some(LogsBound::parse("2025-10-04T17:46:40Z")?),
            until: Some(LogsBound::parse("2025-10-04T17:46:41Z")?),
        };
        let read =
            store
                .reader()
                .connect()?
                .following(&logs_query(TailCount::All, window, None, None))?;

        assert_eq!(messages(&read), ["first", "last"]);
        Ok(())
    }

    /// An instant bound becomes its own milliseconds; an age bound is resolved by the query.
    #[test]
    fn a_logs_window_bound_reads_an_age_or_an_rfc_3339_timestamp() {
        assert_eq!(
            LogsBound::parse("10m"),
            Ok(LogsBound::Age(
                rift_protocol::configuration::Duration::from_millis(600_000)
            ))
        );
        let instant = LogsBound::parse("1970-01-01T00:00:01.5Z").expect("an RFC 3339 instant");
        assert_eq!(
            instant.since(LogQuery::newest(1)),
            LogQuery::newest(1).since_ms(1_500)
        );
        assert_eq!(
            instant.until(LogQuery::newest(1)),
            LogQuery::newest(1).until_ms(1_500)
        );
        let refused = LogsBound::parse("yesterday").expect_err("a word is no bound");
        assert!(refused.contains("RFC 3339"), "{refused}");
    }

    #[tokio::test]
    async fn a_workspace_without_a_database_prints_nothing_and_creates_nothing() -> TestResult {
        let directory = tempfile::tempdir()?;
        let query = logs_query(TailCount::All, LogsWindow::default(), None, None);

        print_logs(
            directory.path(),
            &query,
            TailCount::All,
            &LogsMode::Once,
            &crate::style::Output::plain(),
        )
        .await?;

        assert!(
            !directory.path().join(".rift").exists(),
            "a logs read never creates the state directory"
        );
        Ok(())
    }

    /// `rift server logs` needs no server and no index database: with only
    /// `.rift/metrics` present it reads the records and creates nothing else.
    #[tokio::test]
    async fn logs_print_from_the_metrics_database_alone() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state_directory = directory.path().join(".rift");
        std::fs::create_dir(&state_directory)?;
        let store = LogStore::open(&state_directory.join("metrics"), None).await?;
        store
            .append(
                [LogRecord::new(
                    0,
                    "info",
                    "rift",
                    "index",
                    "index.build",
                    "kept",
                    "{}",
                )],
                1_000,
            )
            .await?;
        store
            .close(tokio::time::Instant::now() + SERVER_STOP_DEADLINE)
            .await?;
        let query = logs_query(TailCount::All, LogsWindow::default(), None, None);

        print_logs(
            directory.path(),
            &query,
            TailCount::All,
            &LogsMode::Once,
            &crate::style::Output::plain(),
        )
        .await?;
        print_logs(
            directory.path(),
            &query,
            TailCount::Newest(5),
            &LogsMode::Once,
            &crate::style::Output::plain(),
        )
        .await?;

        let mut names: Vec<String> = std::fs::read_dir(&state_directory)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_, _>>()?;
        names.retain(|name| !name.starts_with("metrics"));
        assert!(
            names.is_empty(),
            "a logs read creates no other state: {names:?}"
        );
        Ok(())
    }

    /// Printing every record reads page after page while a page comes back full, and
    /// answers the newest record it printed.
    #[tokio::test]
    async fn printing_every_record_reads_past_each_full_page() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state_directory = directory.path().join(".rift");
        std::fs::create_dir(&state_directory)?;
        let store = LogStore::open(&state_directory.join("metrics"), None).await?;
        let records: Vec<LogRecord> = (0..5)
            .map(|index| {
                LogRecord::new(index, "info", "rift", "index", "index.build", "kept", "{}")
            })
            .collect();
        store.append(records, 1_000).await?;
        store
            .close(tokio::time::Instant::now() + SERVER_STOP_DEADLINE)
            .await?;
        let reader =
            rift_mcp::WorkspaceStorage::open_logs(directory.path()).ok_or("recorded logs")?;
        let stored = reader
            .connect()?
            .following(&LogQuery::newest(10).after(0))?;
        assert_eq!(stored.len(), 5);
        let newest = stored.last().ok_or("a stored record")?.identity();

        let printed = super::print_records_after(
            &reader,
            &LogQuery::newest(2),
            0,
            &mut super::LogPrinter::Lines(rift_tracing::LogLines::stored_page()),
        )
        .await?;

        assert_eq!(printed, newest);
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_read_keeps_the_store_failure_on_its_source_chain() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = log_store(&directory).await?;
        let oversized: Vec<LogRecord> = (0..=LOG_BATCH_RECORDS_MAX)
            .map(|_| LogRecord::new(0, "info", "rift", "index", "index.build", "x", "{}"))
            .collect();
        let refused = store
            .append(oversized, 1_000)
            .await
            .expect_err("an oversized batch must be refused");

        let error = errors::cli::server_logs_unavailable()
            .operation("read recorded logs")
            .source(refused)
            .error();

        assert_eq!(error.slug(), errors::cli::server_logs_unavailable::SLUG);
        let rendered = error.to_string();
        assert!(rendered.contains("read recorded logs"), "{rendered}");
        assert!(
            std::error::Error::source(&error).is_some(),
            "the store failure must stay on the source chain"
        );
        Ok(())
    }

    /// A metrics file that is not a database fails each read with the read's operation, and
    /// the store failure stays on the source chain.
    #[tokio::test]
    async fn a_logs_read_the_reader_refuses_names_the_read_and_keeps_its_source() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state_directory = directory.path().join(".rift");
        std::fs::create_dir(&state_directory)?;
        std::fs::write(state_directory.join("metrics"), b"not a sqlite database")?;
        let query = logs_query(TailCount::All, LogsWindow::default(), None, None);

        for tail in [TailCount::All, TailCount::Newest(5)] {
            let refused = print_logs(
                directory.path(),
                &query,
                tail,
                &LogsMode::Once,
                &crate::style::Output::plain(),
            )
            .await
            .expect_err("a file that is not a database cannot be read");

            assert_eq!(refused.slug(), errors::cli::server_logs_unavailable::SLUG);
            let rendered = refused.to_string();
            assert!(rendered.contains("read recorded logs"), "{rendered}");
            assert!(
                std::error::Error::source(&refused).is_some(),
                "the store failure must stay on the source chain"
            );
        }
        Ok(())
    }

    /// A read that panics on its blocking thread is reported as an unavailable read.
    #[tokio::test]
    async fn a_read_that_panics_is_reported_as_an_unavailable_read() -> TestResult {
        use super::{LogQuery, LogReads, StoredLogRecord, read_records};

        fn panicking(
            _reads: &LogReads,
            _query: &LogQuery,
        ) -> Result<Vec<StoredLogRecord>, rift_error::RiftError> {
            panic!("injected read failure")
        }

        let directory = tempfile::tempdir()?;
        let store = log_store(&directory).await?;
        let query = logs_query(TailCount::All, LogsWindow::default(), None, None);

        let refused = read_records(&store.reader(), query, panicking)
            .await
            .expect_err("a panicking read cannot answer");

        assert_eq!(refused.slug(), errors::cli::server_logs_unavailable::SLUG);
        let rendered = refused.to_string();
        assert!(rendered.contains("read recorded logs"), "{rendered}");
        Ok(())
    }

    /// A follow whose read is refused fails at once rather than waiting to poll again.
    #[tokio::test]
    async fn a_follow_whose_read_is_refused_fails_before_it_waits() -> TestResult {
        use super::{LogLines, LogReader, follow_until_interrupt};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("metrics");
        std::fs::write(&path, b"not a sqlite database")?;
        let query = logs_query(TailCount::All, LogsWindow::default(), None, None);
        let interrupted = tokio_util::sync::CancellationToken::new();

        let refused = follow_until_interrupt(
            &LogReader::new(&path),
            &query,
            0,
            &interrupted,
            &mut super::LogPrinter::Lines(LogLines::live_stream()),
        )
        .await
        .expect_err("a file that is not a database cannot be followed");

        assert_eq!(refused.slug(), errors::cli::server_logs_unavailable::SLUG);
        Ok(())
    }

    /// An interrupt that arrives inside the follow loop ends the follow once the read in
    /// flight answers. The first poll enters the loop and returns pending, on the read or on
    /// the poll interval, so the interrupt always lands inside the loop.
    #[tokio::test]
    async fn a_follow_ends_after_the_read_in_flight_when_interrupted() -> TestResult {
        use super::{LogLines, follow_until_interrupt};
        use std::task::{Context, Waker};

        let directory = tempfile::tempdir()?;
        let store = log_store(&directory).await?;
        let followed = LogRecord::new(0, "info", "rift", "index", "index.build", "followed", "{}");
        store.append([followed], 1_000).await?;
        let reader = store.reader();
        let query = logs_query(TailCount::All, LogsWindow::default(), None, None);
        let interrupted = tokio_util::sync::CancellationToken::new();
        let mut lines = super::LogPrinter::Lines(LogLines::live_stream());
        let mut follow = Box::pin(follow_until_interrupt(
            &reader,
            &query,
            0,
            &interrupted,
            &mut lines,
        ));
        let mut context = Context::from_waker(Waker::noop());
        let first_poll = std::future::Future::poll(follow.as_mut(), &mut context);
        assert!(
            first_poll.is_pending(),
            "the loop waits on a read or on its interval"
        );

        interrupted.cancel();

        follow.await?;
        Ok(())
    }

    /// `--follow` prints until the operator interrupts, so a followed read has not ended
    /// when a bound on it elapses. The clock is paused: it advances only while no read is
    /// on a blocking thread, so the bound elapses inside the poll interval of the follow
    /// loop, after the first page printed, on every run.
    #[tokio::test(start_paused = true)]
    async fn a_followed_read_ends_only_on_the_interrupt() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state_directory = directory.path().join(".rift");
        std::fs::create_dir(&state_directory)?;
        let store = LogStore::open(&state_directory.join("metrics"), None).await?;
        let kept = LogRecord::new(0, "info", "rift", "index", "index.build", "kept", "{}");
        store.append([kept], 1_000).await?;
        let query = logs_query(TailCount::All, LogsWindow::default(), None, None);
        let output = crate::style::Output::plain();
        let following = print_logs(
            directory.path(),
            &query,
            TailCount::Newest(5),
            &LogsMode::Following,
            &output,
        );

        let followed = tokio::time::timeout(std::time::Duration::from_secs(2), following).await;

        assert!(followed.is_err(), "a follow ends only on the interrupt");
        Ok(())
    }
}
