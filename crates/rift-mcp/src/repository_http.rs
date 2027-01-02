//! Repository workspace admission, routing, and idle release.

use std::future::IntoFuture as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use rift_error::{RiftError, errors};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::configuration::{SERVER_WORKSPACES_MAX, ServerConfiguration};
use rift_tracing::RunningLogDrain;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::sync::{Mutex as AsyncMutex, OnceCell, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tower_service::Service as _;

use crate::RiftMcp;
use crate::blocking::WorkerLanes;
use crate::election::ElectionGuard;
#[cfg(test)]
use crate::election::claim;
use crate::http::{
    HttpServer, INDEX_COMPACT_PATH, INDEX_COMPACT_STATUS_PATH, INDEX_SYNC_PATH,
    INDEX_SYNC_STATUS_PATH, IdleTracker, MCP_PATH, RequestGate, STATUS_PATH, STOP_PATH, TokenCheck,
    WORKSPACE_ROOT_HEADER, authorize_request, bind_loopback_listener, guard_loopback_boundary,
    mint_token, server_result_metadata, watch_idle_under,
};
use crate::identity::BuildCheckout;
use crate::repository::{ConfigurationHold, RepositoryServing, settled_configuration_hold};
use crate::server::EngineHold;
use crate::server_settings::ServerSettings;
use crate::storage::{RepositoryDatabases, WorkspaceIdentity, WorkspaceStorage};
use crate::validation::IndexSupervisor;
use crate::validation::{ConfigurationFileState, ConfigurationState, configuration_file_state};

const ADMISSION_TIMEOUT: (StatusCode, &str) = (
    StatusCode::SERVICE_UNAVAILABLE,
    "repository admission timed out",
);

/// Maximum workspace root bytes accepted from one request.
const WORKSPACE_ROOT_BYTES_MAX: usize = 4_096;

/// Interval between passes that release idle workspaces and removed worktrees.
const IDLE_EVICTION_TICK: Duration = Duration::from_secs(1);

/// Wall-clock bound one workspace stop spends on its engines, supervisor, and database.
const WORKSPACE_STOP_BOUND: Duration = Duration::from_secs(4);

/// Time one workspace stop keeps for its log consumer's final flush: the engines, index
/// supervisor, and index database stop by this long before the flush's own
/// bound, so the flush writes their close records.
const WORKSPACE_LOG_FLUSH_RESERVE: Duration = Duration::from_millis(500);

/// Time one workspace stop keeps for its metrics database's close, its last step: the log
/// consumer's final flush ends this long before the stop's deadline.
const WORKSPACE_DATABASE_STOP_RESERVE: Duration = Duration::from_millis(500);

// Both reserves leave the index sequence a share of the bound one idle workspace stop
// keeps.
const _: () = assert!(
    WORKSPACE_LOG_FLUSH_RESERVE.as_millis() + WORKSPACE_DATABASE_STOP_RESERVE.as_millis()
        < WORKSPACE_STOP_BOUND.as_millis()
);

// Every workspace a repository process retains gets a log consumer of its own.
const _: () = assert!(RunningLogDrain::WORKSPACE_CONSUMERS_MAX as u64 >= SERVER_WORKSPACES_MAX);

/// Longest wait before the watch reads the file state of the server's `rift.toml` again. The
/// file watcher of the worktree reports an edit at once; this read finds the edit where no
/// watcher runs yet or an event was lost.
const CONFIGURATION_WATCH_TICK: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(1)
};

/// How long the file state of an edited `rift.toml` stays the same before the server reads
/// the file.
const CONFIGURATION_SETTLE: Duration = Duration::from_millis(100);

/// How long an empty or missing `rift.toml` stays so before the server reads it. Such a file
/// is a valid configuration of defaults, and it is also what a save leaves while it runs: a
/// shell empties the file when the command that writes it starts, and an editor that renames
/// the old file away creates the new one after that. An edit that means it goes through within
/// a second. Text that comes later is an edit of its own, which ends at the values of the text.
const CONFIGURATION_EMPTY_SETTLE: Duration = Duration::from_millis(800);

/// How long a `rift config set` that restarts the server itself may take to ask for the stop.
/// A command that ended before that leaves the restart to the server's own watch.
const CONFIGURATION_COMMAND_RESTART: Duration = if cfg!(test) {
    Duration::from_millis(800)
} else {
    Duration::from_secs(10)
};

/// The most waits of [`CONFIGURATION_SETTLE`] one edit takes: a file written without a pause
/// is read as it stands then, and again after its next write.
const CONFIGURATION_SETTLE_WAITS_MAX: usize = 10;

/// The lock a workspace build's turn at the repository's build gate is recorded under.
const REPOSITORY_BUILD_GATE_LOCK: &str = "repository.build_gate";

/// Serves one repository's workspaces through the process's worker lanes.
///
/// Each admitted workspace retains its own server and mutable stores.
pub(crate) async fn serve_repository_http(
    serving: RepositoryServing,
    shutdown: CancellationToken,
    limits: WorkspaceIndexLimits,
    check: TokenCheck,
    checkout: BuildCheckout,
) -> Result<HttpServer, RiftError> {
    serve_repository(
        serving,
        shutdown,
        limits,
        (check, checkout),
        BackgroundIndexing::On,
    )
    .await
}

/// Whether a repository server indexes its newest worktrees without a request. It is off
/// on Windows (#1803).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackgroundIndexing {
    On,
    #[cfg(test)]
    Off,
}

/// The canonical path of `folder`; `operation` names it in the refusal.
async fn canonical_folder(operation: &'static str, folder: PathBuf) -> Result<PathBuf, RiftError> {
    tokio::fs::canonicalize(folder).await.map_err(|error| {
        errors::mcp::http_serve_failed()
            .operation(operation)
            .source(error)
            .error()
    })
}

async fn serve_repository(
    serving: RepositoryServing,
    shutdown: CancellationToken,
    limits: WorkspaceIndexLimits,
    (check, checkout): (TokenCheck, BuildCheckout),
    indexing: BackgroundIndexing,
) -> Result<HttpServer, RiftError> {
    let RepositoryServing {
        authority_root,
        common_directory,
        server: server_configuration,
    } = serving;
    let authority_root = canonical_folder("repository authority root", authority_root).await?;
    let common_directory =
        canonical_folder("repository common directory", common_directory).await?;
    let lanes = WorkerLanes::for_configuration(&server_configuration, Some(&authority_root))?;
    let identity = crate::identity::product_identity(checkout)
        .await
        .map_err(|error| {
            errors::mcp::http_serve_failed()
                .operation("product identity")
                .source(error)
                .error()
        })?;
    let started_settings = started_settings(&authority_root);
    let settings = ServerSettings::new(server_configuration.clone());
    let token = mint_token()?;
    let (port, listener) = bind_loopback_listener(server_configuration.serving_ports())?;
    let stop = shutdown.child_token();
    let idle = Arc::new(IdleTracker::new());
    let registry = Arc::new(RepositoryWorkspaceRegistry {
        peers: crate::peers::PeerIndexes::new(&authority_root),
        authority_root,
        common_directory,
        settings: settings.clone(),
        configuration_moved: Arc::default(),
        limits,
        checkout,
        lanes,
        identity_checks: WorkspaceIdentity::pool()?,
        stop: stop.clone(),
        worktree_changes: Arc::default(),
        build_gate: AsyncMutex::new(()),
        release_gate: AsyncMutex::new(()),
        storage_refusals: std::sync::Mutex::default(),
        workspaces: AsyncMutex::default(),
        databases: Arc::default(),
        stopped_readings: std::sync::Mutex::default(),
        restart: ServerRestart::default(),
    });
    registry.peers.open_through(&registry);
    registry.lanes.memory.repository(&registry);
    registry.route_server_records();
    crate::storage::linked_logs::clean(&registry.common_directory).await;
    start_worktree_activity(&registry, &stop).await;
    start_background_indexing(&registry, indexing);
    let router =
        authenticated_repository_router(Arc::clone(&registry), &token, check, &stop, &idle);
    let serving = tokio::spawn(
        axum::serve(listener, router)
            .with_graceful_shutdown(stop.clone().cancelled_owned())
            .into_future(),
    );
    let idle_watch = tokio::spawn(watch_idle_under(
        Arc::clone(&idle),
        settings.clone(),
        stop.clone(),
    ));
    let repository_idle_watch =
        tokio::spawn(watch_repository_idle(Arc::clone(&registry), stop.clone()));
    // The watch ends with the stop it waits on; nothing joins it.
    let watched = WatchedConfiguration {
        root: registry.authority_root.clone(),
        settings: settings.clone(),
        moved: Arc::clone(&registry.configuration_moved),
        repository: Some(WatchedRepository {
            common_directory: registry.common_directory.clone(),
            held: HeldSettings::new(started_settings),
            restart: registry.restart(),
            worktrees: Arc::clone(&registry.worktree_changes),
        }),
    };
    drop(tokio::spawn(watch_configuration(watched, stop.clone())));
    rift_tracing::info!(
        component = "mcp",
        transport = "http",
        port,
        outcome = "ok",
        "MCP server ready"
    );
    Ok(HttpServer {
        port,
        token,
        identity,
        settings,
        stop,
        serving,
        idle_watch,
        repository_idle_watch: Some(repository_idle_watch),
        supervisor: None,
        engines: None,
        search_index: None,
        logs: None,
        restart: registry.restart(),
        repository_workspaces: Some(registry),
    })
}

/// Starts the indexing of the newest worktrees; the task ends with the stop it waits on and
/// nothing joins it.
fn start_background_indexing(
    registry: &Arc<RepositoryWorkspaceRegistry>,
    indexing: BackgroundIndexing,
) {
    #[cfg(not(windows))]
    if indexing == BackgroundIndexing::On {
        if let Some(root) = initial_storage_root(registry) {
            let deadline = Instant::now() + registry.settings.readiness_timeout();
            drop(tokio::spawn(
                Arc::clone(registry).opened(root, deadline, None),
            ));
        }
        drop(tokio::spawn(Arc::clone(registry).index_newest_worktrees()));
    }
    #[cfg(windows)]
    let _ = (registry, indexing);
}

/// Early storage opening leaves the sole workspace place to the first client.
#[cfg(not(windows))]
fn initial_storage_root(registry: &RepositoryWorkspaceRegistry) -> Option<PathBuf> {
    (registry.settings.workspaces() > 1).then(|| registry.authority_root.clone())
}

/// Starts the worktree activity watch, which wakes the waiters of
/// [`RepositoryWorkspaceRegistry::worktree_changes`]. A repository whose control folders
/// cannot be watched serves without worktree activity; the watch ends with `stop` and nothing
/// joins it.
async fn start_worktree_activity(registry: &RepositoryWorkspaceRegistry, stop: &CancellationToken) {
    match crate::worktree_activity::watch_worktree_activity(
        registry.authority_root.clone(),
        (stop.clone(), Arc::clone(&registry.worktree_changes)),
    )
    .await
    {
        Ok(watch) => drop(watch),
        Err(error) => rift_tracing::warn!(
            component = "mcp",
            operation = "worktree.activity",
            error = %error,
            "worktree activity is not watched"
        ),
    }
}

impl WorkspaceIdentity {
    /// File identity checks must stay available when index work occupies every
    /// compute and Tokio blocking thread. One slow root occupies at most one worker.
    fn pool() -> Result<rayon::ThreadPool, RiftError> {
        rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .thread_name(|index| format!("rift-workspace-identity-{index}"))
            .build()
            .map_err(|error| {
                errors::server::read_task()
                    .operation("workspace identity thread")
                    .detail(error.to_string())
                    .error()
            })
    }

    fn checking(&self) -> std::sync::MutexGuard<'_, Option<watch::Sender<bool>>> {
        self.checking
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Share a queued or running check, even if its first caller left. Remove
    /// it before sending the answer so the next request checks the disk again.
    async fn check_shared(
        self: &Arc<Self>,
        pool: &rayon::ThreadPool,
        compare: impl FnOnce(&Self) -> bool + Send + 'static,
    ) -> Result<bool, watch::error::RecvError> {
        let mut answer = {
            let mut checking = self.checking();
            if let Some(sender) = checking.as_ref() {
                sender.subscribe()
            } else {
                let (sender, answer) = watch::channel(false);
                *checking = Some(sender);
                let identity = Arc::clone(self);
                pool.spawn(move || {
                    // Skip queued work if all callers left before it started.
                    if identity
                        .checking()
                        .take_if(|sender| sender.is_closed())
                        .is_some()
                    {
                        return;
                    }
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        compare(&identity)
                    }));
                    let sender = identity.checking().take();
                    if let (Ok(matches), Some(sender)) = (result, sender) {
                        let _ = sender.send(matches);
                    }
                });
                answer
            }
        };
        answer.changed().await?;
        Ok(*answer.borrow())
    }
}

/// One workspace's service and exclusive workspace-election lease.
struct RepositoryWorkspace {
    root_identity: Arc<WorkspaceIdentity>,
    root_replaced: std::sync::atomic::AtomicBool,
    storing: std::sync::atomic::AtomicBool,
    service: StreamableHttpService<RiftMcp, NeverSessionManager>,
    /// The workspace's server, read for its index status.
    server: RiftMcp,
    syncs: crate::index_sync::ServedSyncs,
    compactions: crate::index_compact::ServedCompactions,
    prunes: crate::index_prune::ServedPrunes,
    supervisor: IndexSupervisor,
    engines: Arc<EngineHold>,
    database: Arc<rift_index::WorkspaceDatabase>,
    /// Registration retained through a cancelled or completed workspace build.
    database_use: Option<Arc<()>>,
    logs: Arc<rift_tracing::LogStore>,
    /// The consumer writing the records that name this workspace into `logs`, when the
    /// process runs a routing log drain.
    log_consumer: AsyncMutex<Option<RunningLogDrain>>,
    stop: CancellationToken,
    activity: Arc<IdleTracker>,
    lease: AsyncMutex<Option<Arc<ElectionGuard>>>,
}

impl RepositoryWorkspace {
    fn http_service(
        server: &RiftMcp,
        stop: CancellationToken,
    ) -> StreamableHttpService<RiftMcp, NeverSessionManager> {
        let handler = server.clone();
        StreamableHttpService::new(
            move || Ok(handler.for_request()),
            Arc::new(NeverSessionManager::default()),
            StreamableHttpServerConfig::default()
                .with_legacy_session_mode(false)
                .with_json_response(true)
                .with_cancellation_token(stop),
        )
    }
}

fn is_storing(cell: &OnceCell<RepositoryWorkspace>) -> bool {
    cell.get()
        .is_some_and(|workspace| workspace.storing.load(std::sync::atomic::Ordering::Acquire))
}

/// One request holds workspace activity until the service returns.
pub(crate) struct RepositoryRequestActivity {
    activity: Arc<IdleTracker>,
}

impl Drop for RepositoryRequestActivity {
    fn drop(&mut self) {
        self.activity.finish();
    }
}

/// Services admitted by one repository server; requests share the process's worker lanes.
pub(crate) struct RepositoryWorkspaceRegistry {
    storage_refusals: std::sync::Mutex<std::collections::BTreeMap<PathBuf, Arc<RiftError>>>,
    authority_root: std::path::PathBuf,
    common_directory: std::path::PathBuf,
    settings: ServerSettings,
    /// Fires when the main worktree's file watcher reports its `rift.toml`.
    configuration_moved: Arc<tokio::sync::Notify>,
    limits: WorkspaceIndexLimits,
    checkout: BuildCheckout,
    lanes: WorkerLanes,
    identity_checks: rayon::ThreadPool,
    stop: CancellationToken,
    /// Wakes its waiters when a new worktree or a `HEAD` move stored new activity, and when
    /// `[server] workspaces` was raised.
    worktree_changes: Arc<tokio::sync::Notify>,
    /// The index states the served worktrees publish, which a worktree admitted later
    /// prepares beside.
    peers: crate::peers::PeerIndexes,
    build_gate: AsyncMutex<()>,
    /// Held for one release pass, so two passes never stop the same workspace at once: the
    /// loser would fail on the closed databases and return while the winner still holds the
    /// workspace in the registry.
    release_gate: AsyncMutex<()>,
    workspaces: AsyncMutex<WorkspacePlaces>,
    databases: Arc<RepositoryDatabases>,
    /// The database readings of the workspaces the process's stop closed.
    stopped_readings: std::sync::Mutex<StoppedReadings>,
    /// Set when the process stops to restart.
    restart: ServerRestart,
}

type WorkspaceCell = Arc<OnceCell<RepositoryWorkspace>>;
type WorkspaceLease = (Arc<ElectionGuard>, Arc<WorkspaceIdentity>);
type ReleasingWorkspace = (Arc<WorkspaceIdentity>, std::sync::Weak<ElectionGuard>);
type LiveWorkspaces = std::collections::BTreeMap<PathBuf, WorkspaceCell>;

#[derive(Default)]
struct WorkspacePlaces {
    live: LiveWorkspaces,
    // A replacement may open under the same election while its predecessor stops.
    releasing: std::collections::BTreeMap<PathBuf, ReleasingWorkspace>,
    /// Indexed places whose workspace was closed, with the last completed read.
    stored: std::collections::BTreeMap<PathBuf, Option<Instant>>,
}

impl WorkspacePlaces {
    fn indexed_count(&self) -> usize {
        self.live.len()
            + self
                .stored
                .keys()
                .filter(|path| !self.live.contains_key(*path))
                .count()
    }
}

impl std::ops::Deref for WorkspacePlaces {
    type Target = LiveWorkspaces;

    fn deref(&self) -> &Self::Target {
        &self.live
    }
}

impl std::ops::DerefMut for WorkspacePlaces {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.live
    }
}

/// Whether a server stopped to restart: the main worktree's `rift.toml` changed a property a
/// repository server reads when it starts, or clients look for the server in another election
/// than the one it holds. The process that served starts the new server once its own election
/// is released.
#[derive(Clone, Debug, Default)]
pub struct ServerRestart(Arc<std::sync::atomic::AtomicBool>);

impl ServerRestart {
    /// Whether the server stopped to restart.
    #[must_use]
    pub fn requested(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn request(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }

    /// An explicit stop wins over a restart the watch asked for.
    fn withdraw(&self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// The readings of the index and metrics databases of the workspaces a process's stop
/// closed. While they are held, the final export of the process still reports each
/// database as its close left it.
///
/// A workspace released while the process keeps serving leaves none: its readings end
/// with it.
#[derive(Default)]
pub(crate) struct StoppedReadings {
    pub(crate) index: Vec<Arc<rift_index::DatabaseReadings>>,
    pub(crate) metrics: Vec<Arc<rift_tracing::StoreReadings>>,
}

impl std::fmt::Debug for RepositoryWorkspaceRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RepositoryWorkspaceRegistry")
            .field("common_directory", &self.common_directory)
            .finish_non_exhaustive()
    }
}

/// The refusal of a workspace whose lease another process holds.
const WORKSPACE_HELD: (StatusCode, &str) = (
    StatusCode::CONFLICT,
    "workspace already has a serving process",
);

/// A retained workspace belongs to a removed or replaced folder and is being released.
const WORKSPACE_CHANGING: (StatusCode, &str) = (StatusCode::CONFLICT, "workspace folder changed");

/// The refusal of a workspace outside the served repository.
const WORKSPACE_OUTSIDE: (StatusCode, &str) = (
    StatusCode::CONFLICT,
    "workspace is outside the served repository",
);

/// The MCP request's deadline passed while its workspace was opening.
const WORKSPACE_PREPARING: (StatusCode, &str) = (
    StatusCode::SERVICE_UNAVAILABLE,
    "workspace preparation is still running",
);

/// The refusal when every place is taken and every held worktree has a read in progress.
const WORKSPACE_LIMIT: (StatusCode, &str) =
    (StatusCode::CONFLICT, "repository workspace limit reached");

/// The worktree supplying server settings retains the sole place.
const WORKSPACE_MAIN_ONLY: (StatusCode, &str) = (
    StatusCode::CONFLICT,
    "settings worktree retains the only place",
);

/// The refusal of a background build that finds no held worktree older than its own.
const WORKSPACE_NOT_OLDER: (StatusCode, &str) = (
    StatusCode::CONFLICT,
    "no held worktree is older than the worktree to index",
);

/// The error of a package question whose worktree this process refused to open. The only
/// place is a setting, so that refusal names the setting to raise.
pub(crate) fn package_refusal(refusal: (StatusCode, &'static str)) -> RiftError {
    if refusal == WORKSPACE_MAIN_ONLY {
        return crate::proxy::workspace_limit_error(crate::http::WorkspaceRefusal::MainOnly);
    }
    errors::server::read_unavailable()
        .operation("package context selection")
        .detail(refusal.1)
        .error()
}

/// What a request for a place may do when every place is taken.
#[derive(Clone, Copy)]
enum Admission {
    /// A read: the oldest worktree with no read leaves; a place in transition is waited for
    /// until `deadline`.
    Read { deadline: Instant },
    /// A background build of a worktree of `activity`: a worktree of older activity leaves;
    /// a place in transition is waited for until `deadline`.
    Background { activity: u64, deadline: Instant },
}

impl Admission {
    fn check_main(self, places: usize, main: bool) -> Result<(), (StatusCode, &'static str)> {
        if places == 1 && main {
            return Err(match self {
                Self::Background { .. } => WORKSPACE_NOT_OLDER,
                Self::Read { .. } => WORKSPACE_MAIN_ONLY,
            });
        }
        Ok(())
    }

    fn busy(self, workspace: &RepositoryWorkspace) -> bool {
        match self {
            Self::Read { .. } => workspace.activity.is_reading(),
            Self::Background { .. } => workspace.activity.active_requests() > 0,
        }
    }
}

impl RepositoryWorkspaceRegistry {
    /// The answer of one refusal. The workspace refusals carry the header and the JSON body
    /// a job client and a proxy classify, the limit refusal with the limit and the held
    /// count; every other one is its status and its text.
    async fn refusal_response(&self, refusal: (StatusCode, &'static str)) -> Response {
        rift_tracing::warn!(
            component = "mcp",
            status = refusal.0.as_u16(),
            refusal = refusal.1,
            "repository request refused"
        );
        if refusal == WORKSPACE_CHANGING {
            crate::http::WorkspaceRefusal::Changing.response()
        } else if refusal == WORKSPACE_PREPARING {
            crate::http::WorkspaceRefusal::Preparing.response()
        } else if refusal == WORKSPACE_HELD {
            crate::http::WorkspaceRefusal::Held.response()
        } else if refusal == WORKSPACE_OUTSIDE {
            crate::http::WorkspaceRefusal::Outside.response()
        } else if refusal == WORKSPACE_MAIN_ONLY {
            crate::http::WorkspaceRefusal::MainOnly.response()
        } else if refusal == WORKSPACE_LIMIT {
            crate::http::WorkspaceRefusal::Limit {
                limit: self.settings.workspaces(),
                held: self.workspaces.lock().await.indexed_count(),
            }
            .response()
        } else {
            refusal.into_response()
        }
    }

    fn storage_refusal(&self, root: &Path) -> Option<Response> {
        let failures = self
            .storage_refusals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::storage::refusal::StorageRefusal::of(failures.get(root)?)
            .map(|refusal| refusal.response())
    }

    fn clear_storage_refusal(&self, root: &Path) {
        self.storage_refusals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(root);
    }

    fn record_storage_refusal(&self, root: &Path, error: &RiftError) {
        self.record_storage_refusal_to(root, error, &mut std::io::stderr());
    }

    fn record_storage_refusal_to(
        &self,
        root: &Path,
        error: &RiftError,
        stderr: &mut impl std::io::Write,
    ) {
        if let Some(refusal) = crate::storage::refusal::StorageRefusal::of(error) {
            self.storage_refusals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(root.to_path_buf(), Arc::new(error.clone()));
            let _ = writeln!(stderr, "{error}: {}", rift_error::causes(error).join(": "));
            rift_tracing::warn!(component = "mcp", %error, path = %root.display(),
                cause = %refusal.error(), "workspace storage refused");
        }
    }

    /// Routes the records of the server itself, which belong to no one workspace, to the
    /// store of the main worktree the server registers at, the authority root. The root is
    /// spelled in its display form, as the `workspace` field and its consumer spell it. A
    /// process with no routing drain routes nothing.
    fn route_server_records(&self) {
        let _ = RunningLogDrain::route_unnamed_to(&self.authority_root.display().to_string());
    }

    /// Forwards one MCP request to the service of the workspace it names.
    async fn route(self: &Arc<Self>, mut request: Request) -> Response {
        let deadline = crate::server::RequestDeadline::starting(self.settings.readiness_timeout());
        // Like the workspace identity check, this must work while writes occupy
        // every Tokio blocking thread and without taking a read permit.
        let common = self.common_directory.clone();
        let missing = crate::blocking::on_pool(&self.identity_checks, move || {
            std::fs::metadata(common)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        });
        let Ok(Ok(missing)) = tokio::time::timeout_at(deadline.at(), missing).await else {
            return crate::http::WorkspaceRefusal::Preparing.response();
        };
        if missing {
            // The election watch owns the two consecutive missing looks before shutdown.
            return crate::http::WorkspaceRefusal::Changing.response();
        }
        request.extensions_mut().insert(deadline);
        let root = self.requested_workspace_root(&request);
        let admitted = rift_tracing::traced!(
            component = "mcp",
            operation = "mcp.workspace_admission",
            async {
                self.requested_workspace(&mut request, |workspace| workspace.service.clone())
                    .await
            }
        );
        let result = tokio::time::timeout_at(deadline.at(), admitted).await;
        let (mut service, _activity) = match result {
            Ok(Ok(admitted)) => admitted,
            Ok(Err(refusal)) if refusal != ADMISSION_TIMEOUT => {
                if let Ok(root) = root.as_ref()
                    && let Some(answer) = self.storage_refusal(root)
                {
                    return answer;
                }
                return self.refusal_response(refusal).await;
            }
            Ok(Err(_)) | Err(_) => {
                // The opening outlives this call. Start its index even when no later call
                // arrives to ask for it, including a refusal before root validation ended.
                if let Ok(root) = root {
                    let registry = Arc::clone(self);
                    drop(tokio::spawn(async move {
                        if let Ok(root) = registry.normalize_workspace_root(root).await
                            && let Ok((server, _activity)) = registry
                                .workspace_for(&root, |workspace| workspace.server.clone())
                                .await
                        {
                            server.supervise().await;
                        }
                    }));
                }
                return self.refusal_response(WORKSPACE_PREPARING).await;
            }
        };
        if std::future::poll_fn(|context| {
            tower_service::Service::<Request>::poll_ready(&mut service, context)
        })
        .await
        .is_err()
        {
            return self
                .refusal_response((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "workspace service unavailable",
                ))
                .await;
        }
        match service.call(request).await {
            Ok(response) => response.map(Body::new),
            Err(never) => match never {},
        }
    }

    /// What `select` takes of the workspace `request` names in its workspace root header,
    /// admitted and built on its first request. A request without the header names the
    /// authority root.
    ///
    /// Each request names its own workspace: the proxy sends the worktree the context of
    /// each call names, so two calls on one connection read two worktrees at once.
    async fn requested_workspace<Selected>(
        self: &Arc<Self>,
        request: &mut Request,
        select: impl FnOnce(&RepositoryWorkspace) -> Selected,
    ) -> Result<(Selected, RepositoryRequestActivity), (StatusCode, &'static str)> {
        let select = |workspace: &RepositoryWorkspace| {
            workspace.server.follow_repository(Arc::downgrade(self));
            select(workspace)
        };
        let workspace_root = self.requested_workspace_root(request)?;
        request.headers_mut().remove(WORKSPACE_ROOT_HEADER);
        let deadline = Instant::now() + self.settings.readiness_timeout();
        let normalize = crate::blocking::OPERATION_END
            .scope(deadline, self.normalize_workspace_root(workspace_root));
        let workspace_root = tokio::time::timeout_at(deadline, normalize)
            .await
            .map_err(|_| ADMISSION_TIMEOUT)??;
        self.workspace_until(&workspace_root, deadline, select)
            .await
    }

    pub(crate) async fn package_workspace(
        self: &Arc<Self>,
        root: &Path,
        retained_only: bool,
        deadline: crate::server::RequestDeadline,
    ) -> Result<Option<(RiftMcp, RepositoryRequestActivity)>, (StatusCode, &'static str)> {
        let (server, activity) = if retained_only {
            let cell = self.workspaces.lock().await.get(root).cloned();
            let Some(cell) = cell.filter(|cell| cell.get().is_some()) else {
                return Ok(None);
            };
            let Ok(admitted) = self
                .active_workspace(root, &cell, |workspace| workspace.server.clone())
                .await
            else {
                return Ok(None);
            };
            if admitted.0.index_status().await.prepared.is_some() {
                return Ok(None);
            }
            admitted
        } else {
            let at = deadline.at();
            let opened = if at <= tokio::time::Instant::now() {
                None
            } else {
                tokio::time::timeout_at(
                    at,
                    self.workspace_for(root, |workspace| workspace.server.clone()),
                )
                .await
                .ok()
            };
            if let Some(admitted) = opened {
                admitted?
            } else {
                let registry = Arc::clone(self);
                let root = root.to_path_buf();
                drop(tokio::spawn(async move {
                    if let Ok((server, _activity)) = registry
                        .workspace_for(&root, |workspace| workspace.server.clone())
                        .await
                    {
                        server.supervise().await;
                    }
                }));
                return Err(WORKSPACE_PREPARING);
            }
        };
        server.follow_repository(Arc::downgrade(self));
        Ok(Some((server, activity)))
    }

    /// The job slots `slots` selects of the workspace `request` names, with the request
    /// and the activity that keeps the workspace retained until the route answers. A job
    /// asked while another worktree builds is taken at once: the job waits for its turn.
    async fn job<Slots: Clone>(
        self: &Arc<Self>,
        mut request: Request,
        slots: impl FnOnce(&RepositoryWorkspace) -> &Slots,
    ) -> Result<(Slots, Request, RepositoryRequestActivity), (StatusCode, &'static str)> {
        let (slots, activity) = self
            .requested_workspace(&mut request, |workspace| slots(workspace).clone())
            .await?;
        Ok((slots, request, activity))
    }

    pub(crate) async fn indexed_places(&self) -> std::collections::BTreeSet<PathBuf> {
        let places = self.workspaces.lock().await;
        places.keys().chain(places.stored.keys()).cloned().collect()
    }

    /// The process status, with the index status of the workspace `request` names when the
    /// process retains it. A status request admits no workspace.
    async fn status(self: &Arc<Self>, root: Option<PathBuf>, idle: &IdleTracker) -> Response {
        let mut status = crate::http::server_status(idle, self.lanes.memory.limit());
        status.held_workspaces = u64::try_from(self.workspaces.lock().await.len()).ok();
        // With no workspace or opening error to look up, status can
        // answer without queuing a filesystem read behind admission.
        if status.held_workspaces == Some(0)
            && self
                .storage_refusals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        {
            return crate::http::status_document(&status);
        }
        if let Some(root) = root {
            // A root that cannot be resolved keeps the refusal recorded under its own spelling.
            let root = self
                .normalize_workspace_root(root.clone())
                .await
                .unwrap_or(root);
            if let Some(refusal) = self.storage_refusal(&root) {
                let deadline = Instant::now() + self.settings.readiness_timeout();
                drop(tokio::spawn(Arc::clone(self).opened(root, deadline, None)));
                return refusal;
            }
            let cell = self.workspaces.lock().await.get(&root).cloned();
            if let Some(workspace) = cell.as_deref().and_then(OnceCell::get) {
                let mut index = workspace.server.index_status().await;
                if let Some(sync) = workspace.syncs.running() {
                    index.indexing = true;
                    index.step = sync.reached.last().copied();
                }
                status.index = Some(index);
            }
        }
        crate::http::status_document(&status)
    }

    fn requested_workspace_root(
        &self,
        request: &Request,
    ) -> Result<std::path::PathBuf, (StatusCode, &'static str)> {
        let path = match request.headers().get(WORKSPACE_ROOT_HEADER) {
            Some(value) if value.as_bytes().len() <= WORKSPACE_ROOT_BYTES_MAX => {
                std::str::from_utf8(value.as_bytes())
                    .map_err(|_| (StatusCode::BAD_REQUEST, "workspace root must be UTF-8"))?
            }
            Some(_) => return Err((StatusCode::BAD_REQUEST, "workspace root exceeds limit")),
            None => self.authority_root.to_str().ok_or((
                StatusCode::BAD_REQUEST,
                "repository authority root must be UTF-8",
            ))?,
        };
        Ok(PathBuf::from(path))
    }

    async fn normalize_workspace_root(
        &self,
        path: PathBuf,
    ) -> Result<PathBuf, (StatusCode, &'static str)> {
        if self.workspaces.lock().await.contains_key(&path) {
            return Ok(path);
        }
        let authority_root = self.authority_root.clone();
        self.lanes
            .read
            .run_with_cancellation("workspace.root", self.stop.clone(), move |_| {
                let root = rift_history::Repository::may_resolve(&authority_root, &path)
                    .then(|| std::fs::canonicalize(path).ok())
                    .flatten()
                    .ok_or((StatusCode::BAD_REQUEST, "workspace root is unavailable"));
                Ok(root.and_then(|root| {
                    if root.is_dir() {
                        Ok(root)
                    } else {
                        Err((StatusCode::BAD_REQUEST, "workspace root is not a directory"))
                    }
                }))
            })
            .await
            .map_err(|_| {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "workspace root validation is unavailable",
                )
            })?
    }

    /// What `select` takes of the retained workspace at `root`, admitted and built on its
    /// first request, with the activity that keeps it from idle release until the request
    /// ends.
    async fn workspace_for<Selected>(
        self: &Arc<Self>,
        root: &Path,
        select: impl FnOnce(&RepositoryWorkspace) -> Selected,
    ) -> Result<(Selected, RepositoryRequestActivity), (StatusCode, &'static str)> {
        let deadline = Instant::now() + self.settings.readiness_timeout();
        self.workspace_until(root, deadline, select).await
    }

    async fn workspace_until<Selected>(
        self: &Arc<Self>,
        root: &Path,
        mut deadline: Instant,
        select: impl FnOnce(&RepositoryWorkspace) -> Selected,
    ) -> Result<(Selected, RepositoryRequestActivity), (StatusCode, &'static str)> {
        let root = root.to_path_buf();
        let mut select = Some(select);
        loop {
            let existing = tokio::time::timeout_at(deadline, self.workspaces.lock())
                .await
                .map_err(|_| ADMISSION_TIMEOUT)?
                .get(&root)
                .cloned();
            let cell = if let Some(cell) =
                existing.filter(|cell| cell.get().is_some() && !is_storing(cell))
            {
                cell
            } else {
                if self.stop.is_cancelled() {
                    return Err(Self::stopping());
                }
                // Opening continues when the client leaves.
                let (ready, admission) = tokio::sync::oneshot::channel();
                let opening = Arc::clone(self).opened(root.clone(), deadline, Some(ready));
                let opening = tokio::spawn(rift_tracing::Span::current().instrument(opening));
                // Bound the caller's wait without interrupting an eviction. If admission
                // fails, the sender drops and the opening returns the refusal below.
                let _ = tokio::time::timeout_at(deadline, admission)
                    .await
                    .map_err(|_| ADMISSION_TIMEOUT)?;
                let (cell, remaining) = opening
                    .await
                    .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "workspace build failed"))??;
                // Jobs wait for the shared build separately. MCP calls still have
                // the deadline set before admission in route.
                deadline = Instant::now() + remaining;
                cell
            };
            let active = self.active_workspace(&root, &cell, |workspace| {
                select.take().expect("a request takes its workspace once")(workspace)
            });
            let answer = tokio::time::timeout_at(deadline, active)
                .await
                .map_err(|_| ADMISSION_TIMEOUT)?;
            if answer.is_ok() || !is_storing(&cell) || Instant::now() >= deadline {
                return answer;
            }
        }
    }

    /// The server of the worktree at `root`, for a comparison that reads its live files. None
    /// when it cannot be opened, as when this process has no place for it or another one serves
    /// it: the comparison then reads the files itself, and the log names the reason.
    ///
    /// # Errors
    ///
    /// Returns `read_unavailable` once this process stops.
    pub(crate) async fn server_for(
        self: &Arc<Self>,
        root: &Path,
    ) -> Result<Option<(RiftMcp, RepositoryRequestActivity)>, RiftError> {
        let opened = self
            .workspace_for(root, |workspace| workspace.server.clone())
            .await;
        match opened {
            Ok(opened) => Ok(Some(opened)),
            Err((_, reason)) if self.stop.is_cancelled() => errors::server::read_unavailable()
                .operation("worktree opening")
                .detail(reason)
                .fail(),
            Err((_, reason)) => {
                rift_tracing::warn!(
                    component = "mcp",
                    root = %root.display(),
                    refusal = reason,
                    "a comparison reads the files of a worktree this process does not serve"
                );
                Ok(None)
            }
        }
    }

    /// The cell of the workspace at `root`, admitted and built for a read. A refused build
    /// is recorded and leaves no cell.
    async fn opened(
        self: Arc<Self>,
        root: PathBuf,
        deadline: Instant,
        ready: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<(WorkspaceCell, Duration), (StatusCode, &'static str)> {
        let cell;
        let workspace;
        let remaining;
        let elapsed = rift_tracing::measure_elapsed!("repository.workspace", {
            let identity;
            (cell, identity) = self
                .admitted_cell(&root, Admission::Read { deadline })
                .await?;
            remaining = deadline.saturating_duration_since(Instant::now());
            if let Some(ready) = ready {
                let _ = ready.send(());
            }
            let named = root.display().to_string();
            workspace = rift_tracing::traced!(
                component = "mcp",
                operation = "repository.workspace",
                workspace = named,
                async {
                    // Admission ends at the reader's deadline. The shared opening can
                    // continue after that reader has received its preparation refusal.
                    cell.get_or_try_init(|| self.build_read_workspace(root.clone(), identity))
                        .await
                }
            )
            .await;
        });
        let elapsed_ms = elapsed
            .ok()
            .map(|((), measurement)| measurement.elapsed().as_millis());
        match workspace {
            Ok(_) => {
                rift_tracing::info!(
                    component = "mcp",
                    root = %root.display(),
                    workspace = %root.display(),
                    elapsed_ms,
                    "repository workspace ready for its first request"
                );
                Ok((cell, remaining))
            }
            Err(error) => {
                rift_tracing::warn!(
                    component = "mcp",
                    root = %root.display(),
                    workspace = %root.display(),
                    elapsed_ms,
                    status = %error.0,
                    refusal = error.1,
                    "repository workspace build refused"
                );
                self.remove_failed_cell(&root, &cell).await;
                Err(error)
            }
        }
    }

    async fn remove_failed_cell(&self, root: &Path, cell: &Arc<OnceCell<RepositoryWorkspace>>) {
        let mut workspaces = self.workspaces.lock().await;
        if workspaces
            .get(root)
            .is_some_and(|current| Arc::ptr_eq(current, cell))
            && cell.get().is_none()
            && Arc::strong_count(cell) == 2
        {
            workspaces.remove(root);
        }
    }

    fn stopping() -> (StatusCode, &'static str) {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "repository server is stopping",
        )
    }

    /// Refuses a workspace outside the repository this process serves.
    async fn validate_membership(
        &self,
        root: PathBuf,
    ) -> Result<WorkspaceIdentity, (StatusCode, &'static str)> {
        let membership = self
            .lanes
            .read
            .run_with_cancellation("workspace.repository", self.stop.clone(), move |_| {
                Ok(WorkspaceIdentity::open(&root).ok())
            })
            .await
            .map_err(|error| {
                if error.slug() == errors::server::read_unavailable::SLUG {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "repository admission timed out",
                    )
                } else if error.slug() == errors::server::read_cancelled::SLUG {
                    Self::stopping()
                } else {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "workspace repository is unavailable",
                    )
                }
            })?;
        if let Some(identity) = membership
            && identity
                .repository
                .as_ref()
                .is_some_and(|repo| repo.common_directory() == self.common_directory)
        {
            Ok(identity)
        } else {
            Err(WORKSPACE_OUTSIDE)
        }
    }

    /// The cell of the workspace at `root` once it is a member of the repository this process
    /// serves: the one way a cell is built for a root not yet held.
    async fn admitted_cell(
        &self,
        root: &Path,
        admission: Admission,
    ) -> Result<(WorkspaceCell, WorkspaceIdentity), (StatusCode, &'static str)> {
        let checking = self.validate_membership(root.to_path_buf());
        let identity = match admission {
            Admission::Read { deadline } => {
                crate::blocking::OPERATION_END
                    .scope(deadline, checking)
                    .await?
            }
            Admission::Background { .. } => {
                let identity = checking.await?;
                // A scheduled worktree can lose its .git entry before admission.
                // Discovery then names the enclosing checkout of a nested worktree.
                if identity.worktree_root() != Some(root) {
                    return Err(WORKSPACE_OUTSIDE);
                }
                identity
            }
        };
        Ok((self.workspace_cell(root, admission).await?, identity))
    }

    /// The cell of the workspace at `root`, registered at once when a place is free. With
    /// every place taken, `admission` lets the held worktree of the oldest activity leave:
    /// the activity is the later of the stored one (creation, `HEAD` moves) and the last
    /// read that ended. The main worktree never leaves, nor does one with a read in
    /// progress; its index on disk stays. A held worktree still initializing or stopping
    /// is a place that frees or fills at once, so the wait for it ends at the admission's
    /// deadline, and the limit refusal means every held worktree has a read in progress.
    /// While one is stopping, no other leaves.
    async fn workspace_cell(
        &self,
        root: &Path,
        admission: Admission,
    ) -> Result<Arc<OnceCell<RepositoryWorkspace>>, (StatusCode, &'static str)> {
        loop {
            if self.stop.is_cancelled() {
                return Err(Self::stopping());
            }
            let held = {
                let mut workspaces = self.workspaces.lock().await;
                if let Some(cell) = workspaces.get(root) {
                    if !is_storing(cell) {
                        return Ok(Arc::clone(cell));
                    }
                    drop(workspaces);
                    wait_for_workspace_transition(admission, &self.stop).await?;
                    continue;
                }
                admission.check_main(
                    self.settings.workspaces(),
                    workspaces.contains_key(&self.authority_root),
                )?;
                if workspaces.stored.contains_key(root)
                    || workspaces.indexed_count() < self.settings.workspaces()
                {
                    let cell = Arc::new(OnceCell::new());
                    workspaces.insert(root.to_path_buf(), Arc::clone(&cell));
                    return Ok(cell);
                }
                let mut held: Vec<_> = workspaces
                    .stored
                    .iter()
                    .filter(|(path, _)| {
                        **path != self.authority_root && !workspaces.contains_key(*path)
                    })
                    .map(|(path, read)| (path.clone(), None, *read))
                    .collect();
                let mut transitioning = false;
                for (path, cell) in workspaces
                    .iter()
                    .filter(|(path, _)| **path != self.authority_root)
                {
                    let Some(workspace) = cell.get() else {
                        transitioning = true;
                        continue;
                    };
                    // Its place frees next, so no other worktree leaves meanwhile.
                    if workspace.stop.is_cancelled() {
                        held.clear();
                        transitioning = true;
                        break;
                    }
                    if !admission.busy(workspace) {
                        held.push((
                            path.clone(),
                            Some(Arc::clone(cell)),
                            workspace.activity.last_read(),
                        ));
                    }
                }
                (held, transitioning)
            };
            let (held, transitioning) = held;
            let leaving = self.oldest_to_leave(held, admission).await;
            if let Some((leaving, cell)) = leaving {
                let Some(cell) = cell else {
                    let _pass = self.release_gate.lock().await;
                    let mut workspaces = self.workspaces.lock().await;
                    if !workspaces.contains_key(&leaving)
                        && workspaces.stored.contains_key(&leaving)
                    {
                        self.store_left(&leaving).await;
                        workspaces.stored.remove(&leaving);
                    }
                    continue;
                };
                let workspaces = self.workspaces.lock().await;
                let still_held = workspaces
                    .get(&leaving)
                    .is_some_and(|current| Arc::ptr_eq(current, &cell));
                let Some(workspace) = cell.get().filter(|_| still_held) else {
                    continue;
                };
                if workspace.stop.is_cancelled() || workspace.activity.is_reading() {
                    continue;
                }
                // The stop is requested under the lock that admits a request, which checks it.
                workspace.stop.cancel();
                drop(workspaces);
                self.release_oldest(&leaving, &cell).await?;
                continue;
            }
            if !transitioning {
                return Err(match admission {
                    Admission::Background { .. } if !self.has_busy_held().await => {
                        WORKSPACE_NOT_OLDER
                    }
                    _ => WORKSPACE_LIMIT,
                });
            }
            wait_for_workspace_transition(admission, &self.stop).await?;
        }
    }

    /// Whether a held worktree other than the main one has a read in progress.
    async fn has_busy_held(&self) -> bool {
        self.workspaces
            .lock()
            .await
            .iter()
            .filter(|(path, _)| **path != self.authority_root)
            .filter_map(|(_, cell)| cell.get())
            .any(|workspace| workspace.activity.active_requests() > 0)
    }

    /// The held worktree of the oldest activity among those with no read in progress that
    /// `admission` lets leave. A background admission replaces only a worktree older than
    /// its own activity.
    async fn oldest_to_leave(
        &self,
        held: Vec<(PathBuf, Option<WorkspaceCell>, Option<Instant>)>,
        admission: Admission,
    ) -> Option<(PathBuf, Option<WorkspaceCell>)> {
        if held.is_empty() {
            return None;
        }
        let root = self.authority_root.clone();
        let stored = tokio::task::spawn_blocking(move || {
            crate::index_management::worktree_states(&root).unwrap_or_default()
        })
        .await
        .unwrap_or_default();
        let now = crate::index_management::unix_millis(std::time::SystemTime::now());
        held.into_iter()
            .map(|(path, cell, read)| {
                let stored = stored
                    .iter()
                    .find(|entry| entry.root == path)
                    .map_or(0, |entry| entry.activity);
                let read = read.map_or(0, |read| {
                    now.saturating_sub(
                        u64::try_from(read.elapsed().as_millis()).unwrap_or(u64::MAX),
                    )
                });
                (stored.max(read), path, cell)
            })
            .filter(|(activity, _, _)| match admission {
                Admission::Background {
                    activity: wanted, ..
                } => *activity < wanted,
                Admission::Read { .. } => true,
            })
            .min_by(
                |(left_activity, left_path, _), (right_activity, right_path, _)| {
                    (left_activity, left_path).cmp(&(right_activity, right_path))
                },
            )
            .map(|(_, path, cell)| (path, cell))
    }

    fn record_release(root: &Path, cause: &str, started: Instant) {
        rift_tracing::info!(
            component = "mcp",
            root = %root.display(),
            workspace = %root.display(),
            cause,
            elapsed_ms = started.elapsed().as_millis(),
            "workspace released"
        );
    }

    /// Stops the workspace at `root` that leaves for a newer worktree and drops its place,
    /// unless the release pass that runs now released it first.
    async fn release_oldest(
        &self,
        root: &Path,
        cell: &Arc<OnceCell<RepositoryWorkspace>>,
    ) -> Result<(), (StatusCode, &'static str)> {
        let Some(workspace) = cell.get() else {
            return Ok(());
        };
        let _pass = self.release_gate.lock().await;
        let held = self
            .workspaces
            .lock()
            .await
            .get(root)
            .is_some_and(|current| Arc::ptr_eq(current, cell));
        if !held {
            return Ok(());
        }
        let started = Instant::now();
        rift_tracing::info!(
            component = "mcp",
            root = %root.display(),
            workspace = %root.display(),
            cause = "oldest",
            "workspace shutdown started"
        );
        if let Err(error) = stop_repository_workspace(
            &self.databases,
            root,
            workspace,
            started + WORKSPACE_STOP_BOUND,
        )
        .await
        {
            rift_tracing::warn!(
                component = "mcp",
                %error,
                root = %root.display(),
                workspace = %root.display(),
                cause = "oldest",
                elapsed_ms = started.elapsed().as_millis(),
                "workspace shutdown failed"
            );
            return Err((StatusCode::SERVICE_UNAVAILABLE, "workspace is stopping"));
        }
        // Stored before the place frees: a later build of this worktree stores its state after.
        self.store_left(root).await;
        let mut workspaces = self.workspaces.lock().await;
        workspaces.stored.remove(root);
        workspaces.remove(root);
        drop(workspaces);
        Self::record_release(root, "oldest", started);
        let cell = Arc::clone(cell);
        drop(tokio::task::spawn_blocking(move || drop(cell)));
        Ok(())
    }

    /// Warns when a linked worktree's `[server]` table differs from the one this process
    /// serves: the process follows the main worktree's own changes through its watch, and a
    /// linked worktree's table is never read.
    async fn warn_ignored_server_selection(&self, root: &std::path::Path, server: &RiftMcp) {
        if root != self.authority_root
            && server.server_configuration().await != self.settings.current()
        {
            rift_tracing::warn!(
                component = "mcp",
                operation = "server.selection",
                root = %root.display(),
                authority = %self.authority_root.display(),
                "the linked worktree's [server] settings are ignored: the server reads \
                 rift.toml of the main worktree only"
            );
        }
    }

    /// Builds the workspace a request asked for and stores its index as the worktree's state
    /// once it is ready. The task ends with the workspace's stop; nothing joins it.
    async fn build_read_workspace(
        &self,
        root: PathBuf,
        identity: WorkspaceIdentity,
    ) -> Result<RepositoryWorkspace, (StatusCode, &'static str)> {
        let workspace = self.build_admitted(root.clone(), identity).await?;
        drop(tokio::spawn(crate::worktree_indexing::record_served_index(
            root,
            workspace.server.clone(),
            (workspace.stop.clone(), Arc::clone(&self.worktree_changes)),
        )));
        Ok(workspace)
    }

    /// A stored workspace can reopen while its previous owner stops.
    /// Join any check of that identity before taking the build gate.
    async fn reopening_lease(
        &self,
        root: &Path,
    ) -> Result<Option<WorkspaceLease>, (StatusCode, &'static str)> {
        let releasing = self.workspaces.lock().await.releasing.get(root).cloned();
        let Some((identity, lease)) = releasing else {
            return Ok(None);
        };
        let Some(lease) = lease.upgrade() else {
            return Ok(None);
        };
        if !self.same_root(&identity, root).await? {
            return Err(WORKSPACE_CHANGING);
        }
        Ok(Some((lease, identity)))
    }

    fn workspace_build_refusal(
        &self,
        root: &Path,
        built: Option<Result<RiftMcp, RiftError>>,
        timeout: Duration,
    ) -> (Instant, (StatusCode, &'static str)) {
        match built {
            None => (Instant::now() + WORKSPACE_STOP_BOUND, Self::stopping()),
            Some(Err(error)) => {
                self.record_storage_refusal(root, &error);
                (
                    Instant::now() + timeout,
                    (StatusCode::SERVICE_UNAVAILABLE, "workspace build failed"),
                )
            }
            Some(Ok(_)) => unreachable!("a built server took the serving branch"),
        }
    }

    #[cfg(test)]
    async fn build_workspace(
        &self,
        root: PathBuf,
    ) -> Result<RepositoryWorkspace, (StatusCode, &'static str)> {
        let identity = WorkspaceIdentity::open(&root).map_err(|_| WORKSPACE_CHANGING)?;
        self.build_admitted(root, identity).await
    }

    async fn build_admitted(
        &self,
        root: PathBuf,
        identity: WorkspaceIdentity,
    ) -> Result<RepositoryWorkspace, (StatusCode, &'static str)> {
        let reopening = self.reopening_lease(&root).await?;
        let timeout = crate::storage::REFUSAL_CLOSE_BOUND;
        // The election claim runs under a read permit taken before the gate: the gate
        // orders the claim and the storage open of the workspaces built at once, never a
        // permit wait, and the server build after it starts no collection.
        let permit = self
            .lanes
            .read
            .admit("workspace.election", &self.stop)
            .await
            .map_err(|_| Self::stopping())?;
        let gate = tokio::select! {
            () = self.stop.cancelled() => return Err(Self::stopping()),
            acquired = rift_tracing::lock(REPOSITORY_BUILD_GATE_LOCK)
                .acquire(self.build_gate.lock()) => acquired,
        };
        if self.stop.is_cancelled() {
            return Err(Self::stopping());
        }
        self.clear_storage_refusal(&root);
        let lease_root = root.clone();
        let (lease, root_identity) = self
            .lanes
            .read
            .run_admitted(
                permit,
                "workspace.election",
                self.stop.clone(),
                move |_, _| Ok(reopen_workspace(&lease_root, identity, reopening)),
            )
            .await
            .map_err(|_| Self::stopping())??;
        let storage = WorkspaceStorage::open_shared(&root, Arc::clone(&lease), &self.databases)
            .await
            .map_err(|error| {
                self.record_storage_refusal(&root, &error);
                (StatusCode::SERVICE_UNAVAILABLE, "workspace build failed")
            })?;
        drop(gate);
        let database = storage.database();
        let database_use = storage.database_use();
        let logs = storage.logs();
        let log_consumer =
            RunningLogDrain::for_workspace(&root.display().to_string(), Arc::clone(&logs));
        // A background opening has no request span. The tasks it starts can outlive
        // any request that opened the workspace.
        let span = rift_tracing::info_span!(parent: None, "workspace.build", component = "mcp", workspace = %root.display());
        // A stop wins over a build in progress: the build ends at once and its storage
        // closes inside the workspace stop bound.
        let built = tokio::select! {
            () = self.stop.cancelled() => None,
            built = span.instrument(RiftMcp::build_with_storage_and_executor(
                &root,
                self.limits,
                storage,
                self.checkout,
                (self.lanes.clone(), self.peers.clone()),
            )) => Some(built.and_then(|server| root_identity.check(&root).map(|()| server))),
        };
        let Some(Ok(server)) = built else {
            // The storage workers hold the store lease: the refusal answers once they
            // stopped, so a retry meets the same refusal instead of a held lease.
            let (deadline, refusal) = self.workspace_build_refusal(&root, built, timeout);
            if let Some(consumer) = log_consumer {
                consumer
                    .stop(reserved_before(deadline, WORKSPACE_DATABASE_STOP_RESERVE))
                    .await;
            }
            close_refused_storage(&self.databases, &root, &database, &logs, deadline).await;
            return Err(refusal);
        };
        self.warn_ignored_server_selection(&root, &server).await;
        server.follow_server_settings(self.settings.clone());
        if root == self.authority_root {
            server.report_configuration_edits(Arc::clone(&self.configuration_moved));
        }
        let supervisor = server.index_supervisor();
        let engines = server.engine_hold();
        let service_stop = self.stop.child_token();
        let activity = server.request_activity();
        activity.begin_serving();
        let syncs = crate::index_sync::ServedSyncs::new(server.clone(), Arc::clone(&activity));
        let compactions =
            crate::index_compact::ServedCompactions::new(server.clone(), Arc::clone(&activity));
        let prunes = crate::index_prune::ServedPrunes::new(server.clone(), Arc::clone(&activity));
        let service = RepositoryWorkspace::http_service(&server, service_stop.clone());
        Ok(RepositoryWorkspace {
            root_identity,
            root_replaced: std::sync::atomic::AtomicBool::new(false),
            storing: std::sync::atomic::AtomicBool::new(false),
            service,
            server,
            syncs,
            compactions,
            prunes,
            supervisor,
            engines,
            database,
            database_use,
            logs,
            log_consumer: AsyncMutex::new(log_consumer),
            stop: service_stop,
            activity,
            lease: AsyncMutex::new(Some(lease)),
        })
    }

    async fn same_root(
        &self,
        identity: &Arc<WorkspaceIdentity>,
        root: &Path,
    ) -> Result<bool, (StatusCode, &'static str)> {
        let root = root.to_path_buf();
        tokio::select! {
            biased;
            () = self.stop.cancelled() => Err(Self::stopping()),
            result = identity.check_shared(&self.identity_checks, move |identity| identity.matches(&root)) =>
                result.map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "workspace identity check failed")),
        }
    }

    /// Marks one request active on the built workspace `cell` holds for `root`, and
    /// answers what `select` takes of it.
    async fn active_workspace<Selected>(
        &self,
        root: &Path,
        cell: &Arc<OnceCell<RepositoryWorkspace>>,
        select: impl FnOnce(&RepositoryWorkspace) -> Selected,
    ) -> Result<(Selected, RepositoryRequestActivity), (StatusCode, &'static str)> {
        let identity = &cell.get().ok_or(WORKSPACE_CHANGING)?.root_identity;
        let same_root = self.same_root(identity, root).await?;
        let mut workspaces = self.workspaces.lock().await;
        if !workspaces
            .get(root)
            .is_some_and(|current| Arc::ptr_eq(current, cell))
        {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "workspace is stopping"));
        }
        let workspace = cell
            .get()
            .ok_or((StatusCode::SERVICE_UNAVAILABLE, "workspace is starting"))?;
        if !same_root {
            workspace
                .root_replaced
                .store(true, std::sync::atomic::Ordering::Release);
            workspace.stop.cancel();
            return Err(WORKSPACE_CHANGING);
        }
        if workspace
            .root_replaced
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(WORKSPACE_CHANGING);
        }
        if workspace.stop.is_cancelled() {
            return Err(Self::stopping());
        }
        workspace.activity.start();
        workspaces.stored.remove(root);
        let activity = RepositoryRequestActivity {
            activity: Arc::clone(&workspace.activity),
        };
        Ok((select(workspace), activity))
    }

    /// Stops every retained workspace before the repository server leaves.
    ///
    /// Every workspace stops at once, each by the shared `deadline`: one workspace's
    /// database close never spends the bound of the workspaces after it. Each stop runs in
    /// a `server.stop` span naming its `root` and its `workspace`, opened as the root of
    /// its own trace: the routing log drain reads a record's workspace from its own field,
    /// the span it was emitted in, and the outermost span, so the close records of the
    /// workspace's databases reach its own store.
    ///
    /// # Errors
    ///
    /// Returns a workspace shutdown failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future aborts the workspace stops still running.
    pub(crate) async fn shutdown(&self, deadline: Instant) -> Result<(), RiftError> {
        let _pass = self.release_gate.lock().await;
        let workspaces = std::mem::take(&mut *self.workspaces.lock().await);
        for cell in workspaces.values() {
            if let Some(workspace) = cell.get() {
                workspace.stop.cancel();
                self.retain_readings(workspace);
            }
        }
        let mut stopping = tokio::task::JoinSet::new();
        for (root, cell) in workspaces.live {
            if cell.get().is_none() {
                continue;
            }
            let databases = Arc::clone(&self.databases);
            let workspace = root.display().to_string();
            let root_label = workspace.clone();
            let stop = rift_tracing::traced!(
                component = "mcp",
                operation = "server.stop",
                root = root_label,
                workspace = workspace,
                async move {
                    let outcome = match cell.get() {
                        Some(workspace) => {
                            stop_repository_workspace(&databases, &root, workspace, deadline).await
                        }
                        None => Ok(()),
                    };
                    drop(tokio::task::spawn_blocking(move || drop(cell)));
                    outcome
                }
            );
            stopping.spawn(stop);
        }
        let mut outcome = Ok(());
        while let Some(joined) = stopping.join_next().await {
            let stopped = joined.unwrap_or_else(|error| {
                errors::mcp::http_serve_failed()
                    .operation("repository workspace shutdown")
                    .source(error)
                    .fail()
            });
            if let Err(error) = stopped {
                outcome = Err(error);
            }
        }
        outcome
    }

    /// Keeps the database readings of `workspace` for [`Self::take_stopped_readings`], each
    /// database once: the worktrees of a repository share one index database.
    fn retain_readings(&self, workspace: &RepositoryWorkspace) {
        let mut stopped = self
            .stopped_readings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = workspace.database.readings();
        if !stopped.index.iter().any(|held| Arc::ptr_eq(held, &index)) {
            stopped.index.push(index);
        }
        stopped.metrics.push(workspace.logs.readings());
    }

    /// The restart mark the configuration watch sets before it stops the process.
    pub(crate) fn restart(&self) -> ServerRestart {
        self.restart.clone()
    }

    /// The readings of the databases [`Self::shutdown`] closed, for the caller to hold
    /// until the process's final export.
    pub(crate) fn take_stopped_readings(&self) -> StoppedReadings {
        std::mem::take(
            &mut *self
                .stopped_readings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Indexes the main worktree and the newest others, up to `[server] workspaces`, with
    /// no request behind them: one build at a time through the collection gate at its
    /// background priority, the newest activity first. A worktree whose stored state
    /// matches its `HEAD` and working tree is not built. A worktree is tried again only
    /// when its activity moves: a new worktree or a `HEAD` move, which `worktree_changes`
    /// signals, goes before the ones waiting. A raised `[server] workspaces` signals it too,
    /// and every worktree is tried again under another limit. Ends with the server's stop.
    #[cfg(not(windows))]
    async fn index_newest_worktrees(self: Arc<Self>) {
        let mut tried = std::collections::BTreeMap::new();
        let mut limit = self.settings.workspaces();
        loop {
            // Enabled before the plan reads the limit and the worktrees: a change during it
            // wakes the wait.
            let changed = self.worktree_changes.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            // Another limit has other places: a worktree refused one may take one now.
            let current = self.settings.workspaces();
            if std::mem::replace(&mut limit, current) != current {
                tried.clear();
            }
            let next = self.next_unindexed(&mut tried).await;
            let wanted = match next {
                Ok(Some(wanted)) => wanted,
                Ok(None) => {
                    tokio::select! {
                        () = self.stop.cancelled() => return,
                        () = changed.as_mut() => continue,
                    }
                }
                Err(error) => {
                    rift_tracing::warn!(
                        component = "mcp",
                        operation = "worktree.indexing",
                        %error,
                        "the worktrees to index could not be read"
                    );
                    tokio::select! {
                        () = self.stop.cancelled() => return,
                        () = changed.as_mut() => continue,
                    }
                }
            };
            if self.stop.is_cancelled() {
                return;
            }
            match self.index_in_background(&wanted).await {
                // Every held worktree has a read in progress: ask again once reads end.
                Err(refusal) if refusal != WORKSPACE_NOT_OLDER => {
                    tokio::select! {
                        () = self.stop.cancelled() => return,
                        () = changed.as_mut() => {}
                        () = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                }
                _ => {
                    tried.insert(wanted.root().to_path_buf(), wanted.activity());
                }
            }
        }
    }

    /// The first wanted worktree not tried at its current activity whose stored state does
    /// not match it. The worktrees that wait are stored as queued. One whose state matches is
    /// recorded as `tried`: the match reads the status of its whole working tree, so it is
    /// read once for each activity, not once for each build of another worktree.
    #[cfg(not(windows))]
    async fn next_unindexed(
        &self,
        tried: &mut std::collections::BTreeMap<PathBuf, u64>,
    ) -> Result<Option<crate::worktree_indexing::Wanted>, RiftError> {
        use crate::index_management::WorktreeState;
        let root = self.authority_root.clone();
        let limit = self.settings.workspaces();
        let known = tried.clone();
        let (next, current) = tokio::task::spawn_blocking(move || {
            let mut waiting = Vec::new();
            let mut current = Vec::new();
            for wanted in crate::worktree_indexing::wanted(&root, limit)? {
                if known.get(wanted.root()) == Some(&wanted.activity()) {
                    continue;
                }
                // A worktree whose status cannot be read is built as any other that waits.
                let is_current = wanted.is_current().unwrap_or_else(|error| {
                    warn_status_unread(wanted.root(), &error);
                    false
                });
                if is_current {
                    current.push((wanted.root().to_path_buf(), wanted.activity()));
                } else {
                    waiting.push(wanted);
                }
            }
            for wanted in waiting.iter().skip(1) {
                if matches!(
                    wanted.state(),
                    WorktreeState::Indexed { .. } | WorktreeState::NotIndexed
                ) {
                    // Without its state this worktree still waits, and the others are built.
                    if let Err(error) = wanted.store(WorktreeState::Queued) {
                        warn_not_stored(&error);
                    }
                }
            }
            // Without its status the build is stored as one that matches no later look.
            let next = waiting.into_iter().next().map(|wanted| {
                wanted.clone().measured().unwrap_or_else(|error| {
                    warn_status_unread(wanted.root(), &error);
                    wanted
                })
            });
            Ok::<_, RiftError>((next, current))
        })
        .await
        .map_err(|error| {
            errors::server::read_unavailable()
                .operation("worktree indexing plan")
                .detail(error.to_string())
                .error()
        })??;
        {
            let mut workspaces = self.workspaces.lock().await;
            for (root, _) in &current {
                // Leave a place for the main worktree to open.
                let reserve = usize::from(
                    root != &self.authority_root
                        && !workspaces.contains_key(&self.authority_root)
                        && !workspaces.stored.contains_key(&self.authority_root),
                );
                if limit > 1
                    && workspaces.indexed_count() + reserve < limit
                    && !workspaces.contains_key(root)
                {
                    workspaces.stored.entry(root.clone()).or_default();
                }
            }
        }
        tried.extend(current);
        Ok(next)
    }

    /// Admits the worktree, starts its build with no read behind it, and stores its
    /// progress and result until the build ends or the server stops.
    ///
    /// # Errors
    /// The refusal of a place: no held worktree is older, or reads hold them all.
    #[cfg(not(windows))]
    async fn index_in_background(
        &self,
        wanted: &crate::worktree_indexing::Wanted,
    ) -> Result<(), (StatusCode, &'static str)> {
        self.index_saving(wanted, RiftMcp::save_background_index)
            .await
    }

    #[cfg(not(windows))]
    async fn index_saving(
        &self,
        wanted: &crate::worktree_indexing::Wanted,
        save: impl AsyncFnOnce(&RiftMcp) -> Result<(), RiftError> + Send,
    ) -> Result<(), (StatusCode, &'static str)> {
        use crate::index_management::WorktreeState;
        use crate::server::maintenance::BackgroundProgress;
        const POLL: Duration = Duration::from_millis(100);
        let root = wanted.root().to_path_buf();
        let admission = Admission::Background {
            activity: wanted.activity(),
            deadline: Instant::now() + WORKSPACE_STOP_BOUND,
        };
        let (cell, identity) = match self.admitted_cell(&root, admission).await {
            Ok(cell) => cell,
            Err(_) if self.stop.is_cancelled() => return Ok(()),
            Err(WORKSPACE_OUTSIDE) => {
                self.store_state(wanted, WorktreeState::NotIndexed).await;
                return Ok(());
            }
            Err(refusal) => return Err(refusal),
        };
        let built = cell
            .get_or_try_init(|| self.build_admitted(root.clone(), identity))
            .await;
        let Ok(workspace) = built else {
            self.store_state(wanted, WorktreeState::NotIndexed).await;
            self.remove_failed_cell(&root, &cell).await;
            return Ok(());
        };
        if !workspace.root_identity.matches(&root) {
            workspace.stop.cancel();
            self.store_state(wanted, WorktreeState::NotIndexed).await;
            return Ok(());
        }
        let active = workspace.activity.begin_background();
        workspace.server.supervise_unasked().await;
        let mut stored = None;
        let mut looks = 0;
        let indexed = loop {
            let progress = workspace.server.background_progress().await;
            let state = match progress {
                BackgroundProgress::Failed => break false,
                BackgroundProgress::Ready(served) => {
                    looks += 1;
                    let live = workspace.server.live_index().await;
                    if live.is_some() || looks == crate::worktree_indexing::LOOKS_MAX {
                        let counts = live.map_or(served, |(_, counts)| counts);
                        let totals = (counts.symbols, counts.edges);
                        if root != self.authority_root {
                            let saved = tokio::select! {
                                () = self.stop.cancelled() => break false,
                                () = workspace.stop.cancelled() => break false,
                                saved = save(&workspace.server) => saved,
                            };
                            if let Err(error) = saved {
                                rift_tracing::warn!(component = "mcp", root = %root.display(),
                                    %error, "the worktree index could not be stored");
                                break false;
                            }
                        }
                        break self.store_indexed(wanted, totals, &workspace.stop).await;
                    }
                    WorktreeState::Indexing { percent: 99 }
                }
                BackgroundProgress::Preparing { percent } => WorktreeState::Indexing { percent },
            };
            if stored.as_ref() != Some(&state) {
                self.store_state(wanted, state.clone()).await;
                stored = Some(state);
            }
            tokio::select! {
                () = self.stop.cancelled() => break false,
                () = workspace.stop.cancelled() => break false,
                () = tokio::time::sleep(POLL) => {}
            }
        };
        if !indexed {
            self.store_state(wanted, WorktreeState::NotIndexed).await;
        }
        drop(active);
        self.release_background(&root, cell, indexed).await;
        Ok(())
    }

    /// Releases an idle linked workspace without giving up its stored place.
    pub(crate) async fn release_for_memory(self: &Arc<Self>) -> bool {
        // Once selected, the release owns the stop and lease cleanup. A
        // cancelled caller only drops its join handle.
        let registry = Arc::clone(self);
        tokio::spawn(async move { registry.release_one().await })
            .await
            .unwrap_or(false)
    }

    async fn release_one(&self) -> bool {
        let held = {
            let places = self.workspaces.lock().await;
            places
                .iter()
                .filter_map(|(root, cell)| {
                    let workspace = cell.get()?;
                    (root != &self.authority_root
                        && !workspace.stop.is_cancelled()
                        && workspace.activity.active_requests() == 0)
                        .then(|| {
                            (
                                root.clone(),
                                Some(Arc::clone(cell)),
                                workspace.activity.last_read(),
                            )
                        })
                })
                .collect()
        };
        let Some((root, Some(cell))) = self
            .oldest_to_leave(
                held,
                Admission::Read {
                    deadline: Instant::now(),
                },
            )
            .await
        else {
            return false;
        };
        let Ok(_pass) = self.release_gate.try_lock() else {
            return false;
        };
        let indexed = self.has_stored_index(&root).await;
        self.release_idle(&root, cell, indexed, false).await
    }

    #[cfg(not(windows))]
    async fn release_background(&self, root: &Path, cell: WorkspaceCell, indexed: bool) {
        // Main supplies the base of linked worktrees and serves the first requests.
        if root == self.authority_root {
            return;
        }
        let _pass = self.release_gate.lock().await;
        self.release_idle(root, cell, indexed, true).await;
    }

    async fn release_idle(
        &self,
        root: &Path,
        cell: WorkspaceCell,
        indexed: bool,
        unread: bool,
    ) -> bool {
        let mut workspaces = self.workspaces.lock().await;
        let Some(workspace) = cell.get().filter(|_| {
            workspaces
                .get(root)
                .is_some_and(|current| Arc::ptr_eq(current, &cell))
        }) else {
            return false;
        };
        if workspace.stop.is_cancelled()
            || workspace.activity.active_requests() > 0
            || (unread && workspace.activity.last_read().is_some())
        {
            return false;
        }
        workspace
            .storing
            .store(true, std::sync::atomic::Ordering::Release);
        workspaces.remove(root);
        if indexed {
            workspaces
                .stored
                .insert(root.to_path_buf(), workspace.activity.last_read());
        } else {
            workspaces.stored.remove(root);
        }
        if let Some(lease) = workspace.lease.lock().await.as_ref() {
            workspaces.releasing.insert(
                root.to_path_buf(),
                (Arc::clone(&workspace.root_identity), Arc::downgrade(lease)),
            );
        }
        workspace.stop.cancel();
        drop(workspaces);
        if let Err(error) = stop_repository_workspace(
            &self.databases,
            root,
            workspace,
            Instant::now() + WORKSPACE_STOP_BOUND,
        )
        .await
        {
            rift_tracing::warn!(component = "mcp", root = %root.display(), workspace = %root.display(), %error,
                "workspace shutdown failed");
        }
        self.workspaces.lock().await.releasing.remove(root);
        let _dropped = tokio::task::spawn_blocking(move || drop(cell)).await;
        rift_tracing::info!(component = "mcp", root = %root.display(), workspace = %root.display(), cause = if unread { "background" } else { "memory" },
            "workspace released");
        true
    }

    #[cfg(not(windows))]
    async fn store_state(
        &self,
        wanted: &crate::worktree_indexing::Wanted,
        state: crate::index_management::WorktreeState,
    ) {
        let wanted = wanted.clone();
        self.store_record(move || wanted.store(state)).await;
    }

    #[cfg(not(windows))]
    async fn store_indexed(
        &self,
        wanted: &crate::worktree_indexing::Wanted,
        totals: (u64, u64),
        stop: &CancellationToken,
    ) -> bool {
        let wanted = wanted.clone();
        let stop = stop.clone();
        self.store_record(move || crate::worktree_indexing::store_served(&wanted, totals, &stop))
            .await
    }

    /// Stores the worktree at `root` as not indexed: it left the index for a newer one.
    async fn store_left(&self, root: &Path) {
        let root = root.to_path_buf();
        self.store_record(move || crate::worktree_indexing::store_left(&root))
            .await;
    }

    async fn store_record(
        &self,
        write: impl FnOnce() -> Result<(), RiftError> + Send + 'static,
    ) -> bool {
        match tokio::task::spawn_blocking(write).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                warn_not_stored(&error);
                false
            }
            Err(_) => false,
        }
    }

    async fn has_stored_index(&self, root: &Path) -> bool {
        let repository = self.authority_root.clone();
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            crate::index_management::worktree_states(&repository).is_ok_and(|states| {
                states.into_iter().any(|entry| {
                    entry.root == root
                        && matches!(
                            entry.state,
                            crate::index_management::WorktreeState::Indexed { .. }
                        )
                })
            })
        })
        .await
        .unwrap_or(false)
    }

    /// Releases each retained workspace that no request read for the idle timeout or whose
    /// root folder is gone: a removed worktree stops being served, whatever its activity.
    ///
    /// A build, a revalidation tick, or a gate turn is no read. The main worktree and a
    /// workspace with a request in progress are never released for idleness. A release
    /// drops the server and its in-memory index; the index on disk stays.
    ///
    /// A workspace whose stop for a newer worktree failed answers no request any more, so the
    /// pass stops it again until its place is free, and stores that it left the index.
    async fn evict_released(&self) {
        let clean = {
            let _pass = self.release_gate.lock().await;
            self.release_workspaces().await
        };
        if clean {
            crate::storage::linked_logs::clean(&self.common_directory).await;
        }
    }

    /// Returns whether Git removed or replaced a workspace during this pass.
    async fn release_workspaces(&self) -> bool {
        let (built, roots) = {
            let mut workspaces = self.workspaces.lock().await;
            // Keep an empty cell while callers can retry through it.
            workspaces.retain(|_, cell| cell.get().is_some() || Arc::strong_count(cell) > 1);
            let built = workspaces
                .iter()
                .filter(|(_, cell)| cell.get().is_some())
                .map(|(root, cell)| (root.clone(), Arc::clone(cell)))
                .collect::<Vec<_>>();
            let roots = workspaces
                .keys()
                .chain(workspaces.stored.keys())
                .cloned()
                .collect();
            (built, roots)
        };
        let removed = removed_roots(roots).await;
        let mut clean = !removed.is_empty();
        self.workspaces
            .lock()
            .await
            .stored
            .retain(|root, _| !removed.contains(root));
        for (root, cell) in built {
            let removed = removed.contains(&root);
            let workspaces = self.workspaces.lock().await;
            let Some(workspace) = cell.get() else {
                continue;
            };
            let replaced = workspace
                .root_replaced
                .load(std::sync::atomic::Ordering::Acquire);
            let idle = root != self.authority_root
                && workspace
                    .activity
                    .unread_deadline(self.settings.idle_timeout())
                    .is_some_and(|deadline| deadline <= Instant::now());
            // The server's own stop cancels every workspace's and releases them itself.
            let left = !idle
                && !removed
                && !replaced
                && workspace.stop.is_cancelled()
                && !self.stop.is_cancelled();
            if !idle && !removed && !replaced && !left {
                continue;
            }
            let cause = match (removed, replaced, idle) {
                (true, _, _) => "removed",
                (false, true, _) => "replaced",
                (false, false, true) => "idle",
                (false, false, false) => "oldest",
            };
            workspace.stop.cancel();
            drop(workspaces);
            let started = Instant::now();
            let deadline = started + WORKSPACE_STOP_BOUND;
            rift_tracing::info!(
                component = "mcp",
                root = %root.display(),
                workspace = %root.display(),
                cause,
                "workspace shutdown started"
            );
            if let Err(error) =
                stop_repository_workspace(&self.databases, &root, workspace, deadline).await
            {
                rift_tracing::warn!(
                    component = "mcp",
                    %error,
                    root = %root.display(),
                    workspace = %root.display(),
                    cause,
                    elapsed_ms = started.elapsed().as_millis(),
                    "workspace shutdown failed"
                );
                continue;
            }
            let storing = is_storing(&cell);
            let keep_place =
                !removed && !replaced && (storing || (idle && self.has_stored_index(&root).await));
            if left && !storing {
                // Before the place frees, as in `release_oldest`.
                self.store_left(&root).await;
            }
            let mut workspaces = self.workspaces.lock().await;
            if workspaces.remove(&root).is_some() && keep_place {
                workspaces
                    .stored
                    .insert(root.clone(), workspace.activity.last_read());
            } else {
                workspaces.stored.remove(&root);
            }
            drop(workspaces);
            Self::record_release(&root, cause, started);
            let dropped = tokio::task::spawn_blocking(move || drop(cell));
            if removed || replaced {
                clean = true;
                let _ = dropped.await;
            }
        }
        clean
    }
}

async fn wait_for_workspace_transition(
    admission: Admission,
    stop: &CancellationToken,
) -> Result<(), (StatusCode, &'static str)> {
    let (Admission::Read { deadline } | Admission::Background { deadline, .. }) = admission;
    if Instant::now() >= deadline {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "repository admission timed out",
        ));
    }
    tokio::select! {
        () = stop.cancelled() => {}
        () = tokio::time::sleep_until(deadline.min(Instant::now() + Duration::from_millis(20))) => {}
    }
    Ok(())
}

#[cfg(not(windows))]
fn warn_status_unread(root: &Path, error: &RiftError) {
    rift_tracing::warn!(
        component = "mcp",
        operation = "worktree.indexing",
        root = %root.display(),
        %error,
        "the status of a worktree could not be read"
    );
}

fn warn_not_stored(error: &RiftError) {
    rift_tracing::warn!(
        component = "mcp",
        operation = "worktree.indexing",
        %error,
        "the worktree state could not be stored"
    );
}

/// A stored workspace can reopen while the previous owner finishes stopping.
fn reopen_workspace(
    root: &Path,
    admitted: WorkspaceIdentity,
    reopening: Option<WorkspaceLease>,
) -> Result<WorkspaceLease, (StatusCode, &'static str)> {
    if let Some((lease, identity)) = reopening {
        return if admitted.matches(root) && identity.matches(root) {
            Ok((lease, identity))
        } else {
            Err(WORKSPACE_CHANGING)
        };
    }
    claim_workspace(root, admitted).map(|(lease, identity)| (Arc::new(lease), identity))
}

/// Claims storage only after retaining the identities its workspace will serve.
fn claim_workspace(
    root: &Path,
    identity: WorkspaceIdentity,
) -> Result<(ElectionGuard, Arc<WorkspaceIdentity>), (StatusCode, &'static str)> {
    // Admission may have waited for a workspace slot or the build gate. Never
    // claim a checkout Git has since emptied as an unversioned folder.
    if identity.repository.is_none() || !identity.matches(root) {
        return Err(WORKSPACE_CHANGING);
    }
    let identity = Arc::new(identity);
    crate::election::claim_location(Arc::clone(&identity), std::fs::File::try_lock)
        .map(|lease| (lease, identity))
        .map_err(|_| WORKSPACE_HELD)
}

/// The roots of `roots` that are no longer folders, read on a blocking thread. A read
/// that panicked names none.
async fn removed_roots(roots: Vec<PathBuf>) -> std::collections::BTreeSet<PathBuf> {
    tokio::task::spawn_blocking(move || roots.into_iter().filter(|root| !root.is_dir()).collect())
        .await
        .unwrap_or_default()
}

/// Stops one workspace's engines, index supervisor, databases, and log consumer by
/// `deadline`.
///
/// The steps keep the order of a workspace server's stop. The engines, the supervisor,
/// then the last workspace closes the index pool by [`WORKSPACE_LOG_FLUSH_RESERVE`] and
/// [`WORKSPACE_DATABASE_STOP_RESERVE`] before `deadline`; the index closes after the
/// supervisor, since the supervisor writes it. The log consumer's final flush follows, by
/// [`WORKSPACE_DATABASE_STOP_RESERVE`] before `deadline`, writing the records of those
/// closes; the metrics database closes last, by `deadline`. No close runs a checkpoint, so
/// each costs its connection's close; an index worker held past its own bound leaves the
/// flush and the metrics close their reserves.
async fn stop_repository_workspace(
    databases: &RepositoryDatabases,
    root: &Path,
    workspace: &RepositoryWorkspace,
    deadline: Instant,
) -> Result<(), RiftError> {
    workspace.stop.cancel();
    let flush_deadline = reserved_before(deadline, WORKSPACE_DATABASE_STOP_RESERVE);
    let indexing_deadline = reserved_before(flush_deadline, WORKSPACE_LOG_FLUSH_RESERVE);
    let indexing = stop_workspace_indexing(databases, root, workspace, indexing_deadline).await;
    let log_consumer = workspace.log_consumer.lock().await.take();
    if let Some(consumer) = log_consumer {
        consumer.stop(flush_deadline).await;
    }
    let logs = crate::http::close_logs(Some(&*workspace.logs), deadline).await;
    let outcome = indexing.and(logs);
    if outcome.is_ok() {
        drop(workspace.lease.lock().await.take());
    }
    outcome
}

/// Releases the index pool and closes the metrics database of a refused workspace, by
/// `deadline`. A close that fails or outlasts `deadline` is recorded; the workers then keep
/// the store lease until they end.
async fn close_refused_storage(
    databases: &RepositoryDatabases,
    root: &Path,
    database: &Arc<rift_index::WorkspaceDatabase>,
    logs: &rift_tracing::LogStore,
    deadline: Instant,
) {
    if let Err(error) = databases.release(root, database, None, deadline).await {
        rift_tracing::warn!(
            component = "mcp",
            %error,
            "the refused workspace's index database did not close"
        );
    }
    if let Err(error) = crate::http::close_logs(Some(logs), deadline).await {
        rift_tracing::warn!(
            component = "mcp",
            %error,
            "the refused workspace's metrics database did not close"
        );
    }
}

/// The instant `reserve` before `deadline`, or `deadline` itself where the clock cannot
/// represent the earlier instant.
fn reserved_before(deadline: Instant, reserve: Duration) -> Instant {
    deadline.checked_sub(reserve).unwrap_or(deadline)
}

/// Stops one workspace's engines and index supervisor, then releases its index pool,
/// by `deadline`.
///
/// The supervisor's cancellation is requested before any engine is asked to leave, so an
/// index build in progress ends at once instead of running while the language servers
/// shut down.
async fn stop_workspace_indexing(
    databases: &RepositoryDatabases,
    root: &Path,
    workspace: &RepositoryWorkspace,
    deadline: Instant,
) -> Result<(), RiftError> {
    let (supervisor, engines) = tokio::join!(
        workspace.supervisor.shutdown(deadline),
        tokio::time::timeout_at(deadline, workspace.engines.shutdown()),
    );
    let engines = engines.map_err(|error| {
        errors::mcp::http_serve_failed()
            .operation("workspace engines shutdown")
            .source(error)
            .error()
    });
    let index = databases
        .release(
            root,
            &workspace.database,
            workspace.database_use.as_ref(),
            deadline,
        )
        .await;
    let database = index.map_err(|error| {
        errors::mcp::http_serve_failed()
            .operation("SQLite worker shutdown")
            .cause(error)
            .error()
    });
    engines.and(supervisor).and(database)
}

async fn watch_repository_idle(
    registry: Arc<RepositoryWorkspaceRegistry>,
    stop: CancellationToken,
) {
    let mut tick = tokio::time::interval(IDLE_EVICTION_TICK);
    // A disconnected reader or a late Git unregister can finish after eviction.
    let mut sweep = tokio::time::interval(Duration::from_secs(60));
    sweep.reset();
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            _ = sweep.tick() => crate::storage::linked_logs::clean(&registry.common_directory).await,
            _ = tick.tick() => registry.evict_released().await,
        }
    }
}

/// The server-start settings this process runs with, from the main worktree's `rift.toml` at
/// `authority_root`: an invalid file starts it with the default tables.
fn started_settings(authority_root: &Path) -> Option<Vec<serde_json::Value>> {
    let started = ConfigurationState::accept(authority_root);
    started.server_start_settings().or_else(|| {
        ConfigurationState {
            startup_memory: None,
            path_rules: Arc::default(),
            accepted: Ok(rift_protocol::configuration::WorkspaceConfiguration::default()),
            file_state: started.file_state.clone(),
        }
        .server_start_settings()
    })
}

/// The `rift.toml` one server follows, and what an edit of it reaches.
pub(crate) struct WatchedConfiguration {
    /// The folder whose `rift.toml` the server reads.
    root: PathBuf,
    settings: ServerSettings,
    /// Fires when the folder's file watcher reports the file.
    moved: Arc<tokio::sync::Notify>,
    /// What a repository server does beyond taking values over; none for the server of a
    /// folder outside Git, which `rift config set` or `rift server restart` restarts.
    repository: Option<WatchedRepository>,
}

/// What an edit of the main worktree's `rift.toml` reaches in a repository server.
struct WatchedRepository {
    common_directory: PathBuf,
    held: HeldSettings,
    restart: ServerRestart,
    /// Fires when the background indexing may find another worktree to index.
    worktrees: Arc<tokio::sync::Notify>,
}

impl WatchedRepository {
    /// Stops the server through `stop` and marks the stop as a restart.
    fn restart_server(&self, root: &Path, stop: &CancellationToken) {
        rift_tracing::info!(
            component = "mcp",
            operation = "server.restart",
            root = %root.display(),
            "the main worktree's rift.toml changed a setting the server reads when it \
             starts; the server restarts"
        );
        self.restart.request();
        stop.cancel();
    }
}

impl WatchedConfiguration {
    /// The `rift.toml` of a folder outside Git, served by `server` under `settings`.
    pub(crate) fn of_folder(root: &Path, server: &RiftMcp, settings: &ServerSettings) -> Self {
        let moved = Arc::default();
        server.report_configuration_edits(Arc::clone(&moved));
        server.follow_server_settings(settings.clone());
        Self {
            root: root.to_path_buf(),
            settings: settings.clone(),
            moved,
            repository: None,
        }
    }

    /// Applies the values of `server` that need no restart to the running server.
    fn take_over(&self, server: &ServerConfiguration) {
        let workspaces = self.settings.workspaces();
        if !self.settings.take_over(server) {
            return;
        }
        if let Some(repository) = &self.repository
            && self.settings.workspaces() > workspaces
        {
            repository.worktrees.notify_waiters();
        }
        rift_tracing::info!(
            component = "mcp",
            operation = "server.settings",
            root = %self.root.display(),
            "the running server took over the edited [server] values"
        );
    }
}

/// Follows the server's `rift.toml`, committed or not: the running server takes over the
/// `[server]` values that need no restart, and a repository server restarts when another
/// server-start property changed.
///
/// The watch wakes when the folder's file watcher reports the file, and every
/// [`CONFIGURATION_WATCH_TICK`]. It parses the file only when the file state moved, once that
/// state stood still for [`CONFIGURATION_SETTLE`], and compares the parsed values, so a
/// comment, the order of the keys, or a default written out changes nothing. An invalid file
/// changes nothing either: its cause is recorded once for each state of the file, and the
/// process keeps its settings until the file is valid again. Server-start values a
/// `rift config set` held for this process keep the settings too, as [`HeldSettings`]
/// decides. A `rift.toml` in a linked worktree is never read here.
pub(crate) async fn watch_configuration(
    mut watched: WatchedConfiguration,
    stop: CancellationToken,
) {
    // The first turn reads the file whatever its state is: an edit made while the server
    // started applies.
    let mut seen = None;
    let mut tick = tokio::time::interval(CONFIGURATION_WATCH_TICK);
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            () = watched.moved.notified() => {}
            _ = tick.tick() => {}
        }
        let state = configuration_file_state(&watched.root);
        if seen.as_ref() == Some(&state) {
            if let Some(repository) = &watched.repository
                && repository.held.command_restart_is_due(Instant::now())
            {
                repository.restart_server(&watched.root, &stop);
                return;
            }
            continue;
        }
        let Some(settled) = configuration_settled(&watched.root, state, &stop).await else {
            return;
        };
        let root = watched.root.clone();
        let common_directory = watched
            .repository
            .as_ref()
            .map(|repository| repository.common_directory.clone());
        let read = tokio::task::spawn_blocking(move || {
            let state = ConfigurationState::accept(&root);
            // Sample the hold between the two file observations. If a command
            // has replaced either one, read the pair again after the write.
            let hold = match common_directory.as_deref().map(settled_configuration_hold) {
                Some(Ok(hold)) => hold,
                Some(Err(error)) if error.kind() == std::io::ErrorKind::WouldBlock => return None,
                Some(Err(_)) | None => None,
            };
            let unmoved = state.file_state == settled && configuration_file_state(&root) == settled;
            unmoved.then_some((state, hold))
        })
        .await;
        let Ok(read) = read else {
            continue;
        };
        let Some((state, hold)) = read else {
            // Read again at once, not at the next tick.
            watched.moved.notify_one();
            continue;
        };
        let settings = state.server_start_settings();
        seen = Some(state.file_state);
        match &state.accepted {
            Ok(configuration) => watched.take_over(&configuration.server),
            Err(error) => {
                let causes = rift_error::causes(&**error).join(": ");
                rift_tracing::warn!(
                    component = "mcp",
                    operation = "server.settings",
                    root = %watched.root.display(),
                    %error,
                    causes,
                    "rift.toml is not valid; the server keeps its settings"
                );
                continue;
            }
        }
        let Some(repository) = &mut watched.repository else {
            continue;
        };
        if !repository.held.restarts(settings, hold) || stop.is_cancelled() {
            continue;
        }
        repository.restart_server(&watched.root, &stop);
        return;
    }
}

/// Waits until the file state of the `rift.toml` in `root`, last read as `state`, stood still,
/// and answers that state; `None` when `stop` ended the wait.
///
/// A file that holds text stands still for [`CONFIGURATION_SETTLE`], and is read after
/// [`CONFIGURATION_SETTLE_WAITS_MAX`] such waits whether it moves on or not. An empty or
/// missing file stands still for [`CONFIGURATION_EMPTY_SETTLE`].
async fn configuration_settled(
    root: &Path,
    mut state: ConfigurationFileState,
    stop: &CancellationToken,
) -> Option<ConfigurationFileState> {
    let mut still = Duration::ZERO;
    // Counted while the file holds text: a save that fills an empty file late has its own
    // time to finish.
    let mut waits = 0;
    loop {
        tokio::select! {
            () = stop.cancelled() => return None,
            () = tokio::time::sleep(CONFIGURATION_SETTLE) => {}
        }
        let current = configuration_file_state(root);
        waits = if current.holds_text() { waits + 1 } else { 0 };
        if current == state {
            still += CONFIGURATION_SETTLE;
        } else {
            state = current;
            still = Duration::ZERO;
        }
        let settled = if state.holds_text() {
            still >= CONFIGURATION_SETTLE || waits >= CONFIGURATION_SETTLE_WAITS_MAX
        } else {
            still >= CONFIGURATION_EMPTY_SETTLE
        };
        if settled {
            return Some(state);
        }
    }
}

/// The server-start settings one repository process keeps, and the hold of a
/// `rift config set` that keeps them while the file moves: with `--no-restart` until the next
/// restart, without it until the command's own restart.
///
/// The command publishes its hold before it writes `rift.toml`, so a read can meet the hold
/// with the file it replaces: the hold stays pending until a read finds the file at its
/// values. From then on it keeps the settings while the file holds those values, whatever
/// live table a later edit changes; the first read that finds a server-start value away
/// from them ends it for good.
///
/// A command that restarts the server itself can end before it does: an interrupt, or a stop
/// that failed. Its hold then lasts for [`CONFIGURATION_COMMAND_RESTART`] only.
struct HeldSettings {
    /// The settings the process started with.
    kept: Option<Vec<serde_json::Value>>,
    /// The hold a read found the file at, until a read finds the file away from it.
    active: Option<ConfigurationHold>,
    /// When a read found the file at the active hold.
    active_since: Instant,
    /// The last hold that ended: a file back at its values restarts.
    ended: Option<ConfigurationHold>,
}

impl HeldSettings {
    fn new(kept: Option<Vec<serde_json::Value>>) -> Self {
        Self {
            kept,
            active: None,
            active_since: Instant::now(),
            ended: None,
        }
    }

    /// Whether the file's server-start `settings` restart the process, with `hold` the hold
    /// file's current record for it. An invalid file (`None`) restarts nothing.
    fn restarts(
        &mut self,
        settings: Option<Vec<serde_json::Value>>,
        hold: Option<ConfigurationHold>,
    ) -> bool {
        let Some(settings) = settings else {
            return false;
        };
        let hold = hold.filter(|hold| Some(hold) != self.ended.as_ref());
        if let Some(hold) = hold
            && hold.settings == settings
        {
            if self.active.as_ref() != Some(&hold) {
                self.active_since = Instant::now();
                if let Some(replaced) = self.active.replace(hold) {
                    self.ended = Some(replaced);
                }
            }
            return false;
        }
        if let Some(active) = self.active.take() {
            if active.settings == settings {
                self.active = Some(active);
                return false;
            }
            self.ended = Some(active);
        }
        Some(&settings) != self.kept.as_ref()
    }

    /// Whether the command that wrote the active hold had its time to restart this server by
    /// `now`, and the server still runs without the held values.
    fn command_restart_is_due(&self, now: Instant) -> bool {
        self.active.as_ref().is_some_and(|hold| {
            hold.command_restarts
                && Some(&hold.settings) != self.kept.as_ref()
                && now >= self.active_since + CONFIGURATION_COMMAND_RESTART
        })
    }
}

fn authenticated_repository_router(
    registry: Arc<RepositoryWorkspaceRegistry>,
    token: &str,
    check: TokenCheck,
    stop: &CancellationToken,
    idle: &Arc<IdleTracker>,
) -> Router {
    let gate = RequestGate {
        token: Arc::from(token),
        check,
        idle: Arc::clone(idle),
    };
    Router::new()
        .route(MCP_PATH, any(repository_mcp_request))
        .layer(middleware::map_response(server_result_metadata))
        .route(STOP_PATH, post(repository_stop_server))
        .route(STATUS_PATH, get(repository_status))
        .route(INDEX_SYNC_PATH, post(repository_start_sync))
        .route(INDEX_SYNC_STATUS_PATH, get(repository_sync_status))
        .route(INDEX_COMPACT_PATH, post(repository_start_compact))
        .route(INDEX_COMPACT_STATUS_PATH, get(repository_compact_status))
        .route(crate::index_prune::PATH, post(repository_start_prune))
        .route(crate::index_prune::STATUS, get(repository_prune_status))
        .with_state(RepositoryRouterState {
            registry,
            stop: stop.clone(),
            idle: Arc::clone(idle),
        })
        .layer(middleware::from_fn_with_state(gate, authorize_request))
        .layer(middleware::from_fn(guard_loopback_boundary))
}

async fn repository_mcp_request(
    State(state): State<RepositoryRouterState>,
    request: Request,
) -> Response {
    state.registry.route(request).await
}

async fn repository_status(
    State(state): State<RepositoryRouterState>,
    request: Request,
) -> Response {
    let root = state.registry.requested_workspace_root(&request).ok();
    drop(request);
    state.registry.status(root, &state.idle).await
}

async fn repository_start_prune(
    State(state): State<RepositoryRouterState>,
    request: Request,
) -> Response {
    match state.registry.job(request, |held| &held.prunes).await {
        Ok((prunes, request, _activity)) => {
            crate::index_prune::start_repository(prunes, request).await
        }
        Err(refusal) => state.registry.refusal_response(refusal).await,
    }
}
async fn repository_prune_status(
    State(state): State<RepositoryRouterState>,
    AxumPath(id): AxumPath<u64>,
    request: Request,
) -> Response {
    match state.registry.job(request, |held| &held.prunes).await {
        Ok((prunes, _, _activity)) => crate::index_prune::status(State(prunes), AxumPath(id)).await,
        Err(refusal) => state.registry.refusal_response(refusal).await,
    }
}

async fn repository_start_sync(
    State(state): State<RepositoryRouterState>,
    request: Request,
) -> Response {
    match state.registry.job(request, |held| &held.syncs).await {
        Ok((syncs, request, _activity)) => {
            crate::index_sync::start_sync(State(syncs), request).await
        }
        Err(refusal) => state.registry.refusal_response(refusal).await,
    }
}

async fn repository_sync_status(
    State(state): State<RepositoryRouterState>,
    AxumPath(id): AxumPath<u64>,
    request: Request,
) -> Response {
    match state.registry.job(request, |held| &held.syncs).await {
        Ok((syncs, _, _activity)) => {
            crate::index_sync::sync_status(State(syncs), AxumPath(id)).await
        }
        Err(refusal) => state.registry.refusal_response(refusal).await,
    }
}

async fn repository_start_compact(
    State(state): State<RepositoryRouterState>,
    request: Request,
) -> Response {
    match state.registry.job(request, |held| &held.compactions).await {
        Ok((compactions, _, _activity)) => {
            crate::index_compact::start_compact(State(compactions)).await
        }
        Err(refusal) => state.registry.refusal_response(refusal).await,
    }
}

async fn repository_compact_status(
    State(state): State<RepositoryRouterState>,
    AxumPath(id): AxumPath<u64>,
    request: Request,
) -> Response {
    match state.registry.job(request, |held| &held.compactions).await {
        Ok((compactions, _, _activity)) => {
            crate::index_compact::compact_status(State(compactions), AxumPath(id)).await
        }
        Err(refusal) => state.registry.refusal_response(refusal).await,
    }
}

#[derive(Clone)]
struct RepositoryRouterState {
    registry: Arc<RepositoryWorkspaceRegistry>,
    stop: CancellationToken,
    idle: Arc<IdleTracker>,
}

async fn repository_stop_server(State(state): State<RepositoryRouterState>) -> StatusCode {
    state.registry.restart.withdraw();
    state.stop.cancel();
    StatusCode::ACCEPTED
}

#[cfg(test)]
mod tests {
    /// An admission that may replace the oldest worktree. It waits for worktrees that start or
    /// stop, which a loaded machine does slowly; no test claims how long.
    fn asked() -> super::Admission {
        super::Admission::Read {
            deadline: super::Instant::now() + super::Duration::from_secs(30),
        }
    }

    use super::{BackgroundIndexing, serve_repository};

    /// Serves the repository with no background indexing, so a test starts from workspaces
    /// that only its own requests build.
    async fn serve_repository_http(
        serving: RepositoryServing,
        shutdown: CancellationToken,
        limits: WorkspaceIndexLimits,
        check: TokenCheck,
        checkout: BuildCheckout,
    ) -> Result<HttpServer, rift_error::RiftError> {
        serve_repository(
            serving,
            shutdown,
            limits,
            (check, checkout),
            BackgroundIndexing::Off,
        )
        .await
    }
    use crate::http::{HttpServer, TokenCheck, WORKSPACE_ROOT_HEADER};
    use crate::identity::BuildCheckout;
    use crate::repository::RepositoryServing;
    use reqwest::header::{HeaderName, HeaderValue};
    use rift_index::WorkspaceIndexLimits;
    use rift_protocol::lock::ServerLock;
    use rmcp::ServiceExt as _;
    use rmcp::model::CallToolRequestParams;
    use rmcp::transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    };
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    /// Captures `rift_mcp::repository_http` at `info`: a failed test prints idle eviction records.
    fn diagnostic_log() -> Result<rift_tracing::ScopedRecorder, rift_tracing::LogFilterError> {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_mcp::repository_http=info")
            .install()?;
        Ok(recorder)
    }

    /// The retained workspace roots, and each one's idle state for the release bound failure,
    /// read under one registry lock.
    async fn retained_workspaces(
        registry: &super::RepositoryWorkspaceRegistry,
    ) -> (Vec<std::path::PathBuf>, String) {
        let now = tokio::time::Instant::now();
        let workspaces = registry.workspaces.lock().await;
        let roots = workspaces.keys().cloned().collect::<Vec<_>>();
        let states = workspaces
            .iter()
            .map(|(root, cell)| match cell.get() {
                None => format!("{}: no workspace in the cell", root.display()),
                Some(workspace) => {
                    let deadline = workspace
                        .activity
                        .idle_deadline(registry.settings.idle_timeout());
                    format!(
                        "{}: request active {}, stop cancelled {}, idle deadline passed by {:?}, \
                         idle deadline ahead by {:?}",
                        root.display(),
                        deadline.is_none(),
                        workspace.stop.is_cancelled(),
                        deadline.and_then(|deadline| now.checked_duration_since(deadline)),
                        deadline.and_then(|deadline| deadline.checked_duration_since(now)),
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        (roots, states)
    }

    /// Keeps `kept` active until it is the only retained workspace and has outlived its own
    /// idle deadline by one eviction tick. Fails once the release bound passes: after the
    /// last answer from an expired root, the idle timeout, one eviction tick, and one stop
    /// bound per expired root.
    async fn keep_one_until_others_release(
        server: &HttpServer,
        kept: &Path,
        symbol: &str,
        expired_roots: u32,
        others_answered: tokio::time::Instant,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let kept_root = std::fs::canonicalize(kept)?;
        let kept_outlived = tokio::time::Instant::now()
            + registry.settings.idle_timeout()
            + super::IDLE_EVICTION_TICK;
        let released_by = others_answered
            + registry.settings.idle_timeout()
            + super::IDLE_EVICTION_TICK
            + super::WORKSPACE_STOP_BOUND * expired_roots;
        rift_tracing::info!("keep-alive requests started");
        loop {
            let _ = repository_symbol(server, kept, symbol).await?;
            let (retained_roots, states) = retained_workspaces(registry).await;
            let now = tokio::time::Instant::now();
            if retained_roots.as_slice() == std::slice::from_ref(&kept_root) && now >= kept_outlived
            {
                return Ok(());
            }
            if now >= released_by.max(kept_outlived) {
                return Err(format!(
                    "retained {retained_roots:?} past the release bound\n{states}"
                )
                .into());
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// The context that names the checkout at `root`: `worktree=.` for the main worktree, the
    /// Git worktree name for a linked one.
    fn worktree_context(root: &Path) -> Result<String, Box<dyn std::error::Error>> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--absolute-git-dir"])
            .output()?;
        let git_dir = std::path::PathBuf::from(String::from_utf8(output.stdout)?.trim());
        let linked = git_dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|parent| parent == "worktrees");
        let name = match git_dir.file_name().and_then(|name| name.to_str()) {
            Some(name) if linked => name.to_owned(),
            _ => ".".to_owned(),
        };
        Ok(format!("worktree={name}"))
    }

    struct RepositorySymbol {
        entry: serde_json::Value,
        revision: serde_json::Value,
        /// What the server answered to `symbols` when it refused the call.
        refusal: Option<String>,
    }

    /// One request of a read and the time it took.
    type Step = (&'static str, Duration);

    async fn repository_symbol(
        server: &HttpServer,
        root: &Path,
        name: &str,
    ) -> Result<RepositorySymbol, Box<dyn std::error::Error>> {
        let context = worktree_context(root)?;
        Box::pin(repository_symbol_in_steps(
            server,
            root,
            name,
            &context,
            &mut Vec::new(),
        ))
        .await
    }

    /// Reads the symbol `name` as [`repository_symbol`] does, and adds every request it makes
    /// to `steps`, a failed one too. The connect opens a worktree that is not served yet.
    async fn repository_symbol_in_steps(
        server: &HttpServer,
        root: &Path,
        name: &str,
        context: &str,
        steps: &mut Vec<Step>,
    ) -> Result<RepositorySymbol, Box<dyn std::error::Error>> {
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&std::fs::canonicalize(root)?.to_string_lossy())?,
        );
        let started = tokio::time::Instant::now();
        let service = ().serve(StreamableHttpClientTransport::from_config(config)).await;
        steps.push(("connect", started.elapsed()));
        let service = service?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let lexical = oxrdf::Literal::from(name);
        let statement = format!("SELECT ?id {{ ?id a :Symbol; :name {lexical} }}");
        let (selected, revision) = loop {
            let started = tokio::time::Instant::now();
            let response = service
                .call_tool(
                    CallToolRequestParams::new("search").with_arguments(
                        serde_json::json!({"query": statement, "context": context})
                            .as_object()
                            .cloned()
                            .ok_or("tool arguments must be an object")?,
                    ),
                )
                .await;
            steps.push(("search", started.elapsed()));
            let response = response?;
            let ids = response
                .structured_content
                .as_ref()
                .and_then(|content| content["answer"]["bindings"].as_array())
                .into_iter()
                .flatten()
                .filter(|row| row["id"]["type"] == "iri")
                .filter_map(|row| row["id"]["value"].as_str())
                .collect::<Vec<_>>();
            if let [id] = ids.as_slice() {
                break (
                    rift_protocol::read::SymbolAddress::parse(id)?,
                    response.structured_content.as_ref().ok_or("query result")?["context"]["worktree"].clone(),
                );
            }
            if ids.len() > 1 || tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "one captured declaration identity must match {name}: {response:?}"
                )
                .into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let started = tokio::time::Instant::now();
        let response = service
            .call_tool(
                CallToolRequestParams::new("symbols").with_arguments(
                    serde_json::json!({"symbol": selected, "context": context})
                        .as_object()
                        .cloned()
                        .ok_or("tool arguments must be an object")?,
                ),
            )
            .await;
        steps.push(("symbols", started.elapsed()));
        let response = response?;
        let refusal = (response.is_error == Some(true)).then(|| format!("{response:?}"));
        service.cancel().await?;
        let answer = response
            .structured_content
            .ok_or_else(|| format!("structured content must be served: {refusal:?}"))?;
        Ok(RepositorySymbol {
            entry: answer["symbols"][0].clone(),
            revision,
            refusal,
        })
    }

    #[tokio::test]
    async fn failed_initializer_keeps_a_waiters_successful_workspace_registered()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = std::fs::canonicalize(directory.path())?;
        crate::server::hermetic_workspace(&root, "")?;
        std::fs::write(root.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "add workspace source");
        let repository = rift_history::Repository::open(&root)?;
        let shutdown = CancellationToken::new();
        let server = serve_repository_http(
            RepositoryServing {
                authority_root: root.clone(),
                common_directory: repository.common_directory().to_path_buf(),
                server: crate::validation::ConfigurationState::accept(&root).server_configuration(),
            },
            shutdown.clone(),
            WorkspaceIndexLimits::default(),
            TokenCheck::Required,
            BuildCheckout::Unversioned,
        )
        .await?;
        let registry = Arc::clone(
            server
                .repository_workspaces
                .as_ref()
                .ok_or("workspace registry exists")?,
        );
        let cell = registry
            .workspace_cell(&root, asked())
            .await
            .map_err(|error| format!("{error:?}"))?;
        let retry_cell = Arc::clone(&cell);
        let (first_started, is_first_started) = tokio::sync::oneshot::channel();
        let (fail, failure_allowed) = tokio::sync::oneshot::channel();
        let first_registry = Arc::clone(&registry);
        let first_root = root.clone();
        let first = tokio::spawn(async move {
            let result = cell
                .get_or_try_init(|| async {
                    let _ = first_started.send(());
                    let _ = failure_allowed.await;
                    Err((axum::http::StatusCode::CONFLICT, "fixture startup failure"))
                })
                .await;
            assert!(result.is_err());
            first_registry.remove_failed_cell(&first_root, &cell).await;
        });
        is_first_started.await?;
        let (retry_started, is_retry_started) = tokio::sync::oneshot::channel();
        let (succeed, success_allowed) = tokio::sync::oneshot::channel();
        let retry_registry = Arc::clone(&registry);
        let retry_root = root.clone();
        let retry = tokio::spawn(async move {
            retry_cell
                .get_or_try_init(|| async {
                    let _ = retry_started.send(());
                    let _ = success_allowed.await;
                    retry_registry.build_workspace(retry_root.clone()).await
                })
                .await?;
            let _service = retry_registry
                .active_workspace(&retry_root, &retry_cell, |_| ())
                .await?;
            Ok::<_, (axum::http::StatusCode, &'static str)>(())
        });
        fail.send(())
            .map_err(|()| "first initializer still waits")?;
        first.await?;
        is_retry_started.await?;
        assert!(
            registry.workspaces.lock().await.contains_key(&root),
            "failed request cannot remove a retrying caller's cell"
        );
        succeed
            .send(())
            .map_err(|()| "retry initializer still waits")?;
        retry
            .await?
            .map_err(|error| format!("retry must serve through retained cell: {error:?}"))?;
        assert!(
            crate::election::claim(&root).is_err(),
            "successful retry owns the workspace store"
        );
        shutdown.cancel();
        let (_deadline, outcome) = server.stopped(Duration::from_secs(5)).await;
        outcome?;
        assert!(
            crate::election::claim(&root).is_ok(),
            "clean shutdown releases the workspace store"
        );
        Ok(())
    }

    fn profile_workspaces(
        authority: &Path,
        fixtures: &[(&str, &str)],
    ) -> Result<Vec<std::path::PathBuf>, Box<dyn std::error::Error>> {
        use std::fmt::Write as _;
        let mut configuration = "[server]\ntimeouts.idle = \"10s\"\n".to_owned();
        let mut roots = Vec::new();
        for &(directory_name, symbol) in fixtures {
            let root = authority.join(directory_name);
            std::fs::create_dir_all(&root)?;
            writeln!(
                configuration,
                "\n[profiles.{directory_name}]\nroot = '{directory_name}'"
            )?;
            std::fs::write(root.join("lib.rs"), format!("pub fn {symbol}() {{}}\n"))?;
            std::fs::write(
                root.join("Cargo.toml"),
                "[package]\nname='workspace_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            )?;
            roots.push(root);
        }
        crate::server::hermetic_workspace(authority, &configuration)?;
        rift_history::fixture::init(authority);
        rift_history::fixture::commit_all(authority, "add workspace sources");
        Ok(roots)
    }

    async fn assert_repository_tools_list(
        http: &reqwest::Client,
        server: &HttpServer,
        root: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let response = http
            .post(format!("http://127.0.0.1:{}/api/mcp", server.port()))
            .bearer_auth(server.token())
            .header(
                WORKSPACE_ROOT_HEADER,
                std::fs::canonicalize(root)?.to_string_lossy().as_ref(),
            )
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2026-07-28")
            .header("Mcp-Method", "tools/list")
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/list",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientInfo": {"name": "agent-a", "version": "1.0.0"},
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }
                }
            }))
            .send()
            .await?;
        assert_eq!(
            response.status(),
            reqwest::StatusCode::OK,
            "{}",
            response.text().await?
        );
        let answer: serde_json::Value = response.json().await?;
        assert_eq!(answer["id"], serde_json::json!(7), "{answer}");
        assert_eq!(
            answer["result"]["resultType"],
            serde_json::json!("complete"),
            "{answer}"
        );
        assert_eq!(
            answer["result"]["_meta"]["io.modelcontextprotocol/serverInfo"],
            serde_json::json!({"name": "rift", "version": env!("CARGO_PKG_VERSION")}),
            "{answer}"
        );
        assert_eq!(
            answer["result"]["ttlMs"],
            serde_json::json!(3_600_000),
            "{answer}"
        );
        assert_eq!(
            answer["result"]["cacheScope"],
            serde_json::json!("public"),
            "{answer}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn repository_http_routes_each_workspace_root() -> Result<(), Box<dyn std::error::Error>>
    {
        let _log = diagnostic_log()?;
        let directory = tempfile::tempdir()?;
        let authority = directory.path();
        let fixtures = [
            ("first", "amber"),
            ("second", "cedar"),
            ("third", "indigo"),
            ("fourth", "quartz"),
        ];
        let roots = profile_workspaces(authority, &fixtures)?;
        let server_configuration =
            crate::validation::ConfigurationState::accept(authority).server_configuration();
        for root in &roots {
            assert!(!root.join("rift.toml").exists());
            assert_eq!(
                crate::validation::ConfigurationState::accept(root).server_configuration(),
                server_configuration,
                "profile uses the root server settings"
            );
        }
        let repository = rift_history::Repository::open(authority)?;
        let common_directory = repository.common_directory().to_path_buf();
        let shutdown = CancellationToken::new();
        let server = serve_repository_http(
            RepositoryServing {
                authority_root: authority.to_path_buf(),
                common_directory,
                server: server_configuration,
            },
            shutdown.clone(),
            WorkspaceIndexLimits::default(),
            TokenCheck::Required,
            BuildCheckout::Unversioned,
        )
        .await?;

        let http = reqwest::Client::new();
        for root in &roots {
            assert_repository_tools_list(&http, &server, root).await?;
        }

        let amber = repository_symbol(&server, &roots[0], "amber").await?;
        assert!(
            crate::election::claim(&roots[0]).is_err(),
            "standalone workspace server cannot share one workspace store"
        );
        let cedar = repository_symbol(&server, &roots[1], "cedar").await?;
        let indigo = repository_symbol(&server, &roots[2], "indigo").await?;
        let others_answered = tokio::time::Instant::now();
        let quartz = repository_symbol(&server, &roots[3], "quartz").await?;
        for (answer, (_, name)) in [&amber, &cedar, &indigo, &quartz].into_iter().zip(fixtures) {
            assert_repository_symbol(answer, name)?;
        }
        let expired_roots = u32::try_from(roots.len() - 1)?;
        keep_one_until_others_release(&server, &roots[3], "quartz", expired_roots, others_answered)
            .await?;
        let released_lease = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(lease) = crate::election::claim(&roots[0]) {
                    break lease;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        drop(released_lease);
        assert!(crate::election::claim(&roots[3]).is_err());
        let lock = ServerLock {
            port: server.port(),
            token: server.token().to_owned(),
            pid: std::process::id(),
            identity: server.identity.clone(),
            server: rift_protocol::configuration::ServerConfiguration::default(),
            root: None,
            namespace: None,
        };
        crate::http::request_stop(&lock)
            .await
            .expect("repository stop request must be accepted");
        assert!(
            server.stop.is_cancelled(),
            "accepted stop request cancels serving"
        );
        assert!(
            !shutdown.is_cancelled(),
            "serving stop leaves caller token alone"
        );
        let (_, stopped) = server.stopped(Duration::from_secs(20)).await;
        stopped?;
        let lease = crate::election::claim(&roots[3])?;
        drop(lease);
        Ok(())
    }

    fn assert_repository_symbol(
        answer: &RepositorySymbol,
        name: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(answer.entry["name"], name, "{:?}", answer.entry);
        assert!(answer.entry.get("outcome").is_none());
        assert_eq!(answer.entry["sources"].as_array().map(Vec::len), Some(1));
        let uri: rift_protocol::identity::SourceAddress =
            serde_json::from_value(answer.entry["sources"][0]["source"].clone())?;
        assert_eq!(
            uri.target(),
            &rift_protocol::identity::SourceTarget::Path("lib.rs".into())
        );
        assert_eq!(
            uri.range().ok_or("source range")?.end,
            format!("pub fn {name}() {{}}").len() as u64
        );
        Ok(())
    }

    /// Adds a detached linked worktree of `main` in a new folder of `parent`, and answers
    /// its canonical root.
    ///
    /// Git is given the folder as `parent` spells it: on Windows a canonical path is a
    /// verbatim one, which Git refuses to create.
    fn add_linked_worktree(
        main: &Path,
        parent: &Path,
    ) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        let linked = parent.join("linked");
        rift_history::fixture::git(
            main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        Ok(std::fs::canonicalize(linked)?)
    }

    /// A committed main worktree and one linked worktree of it holding another symbol,
    /// both canonical, with the folder that holds the linked one.
    fn main_and_linked_worktree() -> Result<
        (
            tempfile::TempDir,
            tempfile::TempDir,
            std::path::PathBuf,
            std::path::PathBuf,
        ),
        Box<dyn std::error::Error>,
    > {
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path())?;
        std::fs::write(
            main.join("Cargo.toml"),
            "[package]\nname='workspace_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        rift_history::fixture::commit_all(&main, "add package manifest");
        let linked_parent = tempfile::tempdir()?;
        let linked = add_linked_worktree(&main, linked_parent.path())?;
        std::fs::write(linked.join("lib.rs"), "pub fn cedar() {}\n")?;
        Ok((directory, linked_parent, main, linked))
    }

    async fn repository_server(main: &Path) -> Result<HttpServer, Box<dyn std::error::Error>> {
        let serving =
            crate::repository::repository_serving(main).ok_or("the fixture is a Git repository")?;
        Ok(serve_repository_http(
            serving,
            CancellationToken::new(),
            WorkspaceIndexLimits::default(),
            TokenCheck::Required,
            BuildCheckout::Unversioned,
        )
        .await?)
    }

    /// The proxy has its own runtime, just as when it is a separate process.
    /// Both server blocking threads stay occupied until the current answers arrive.
    #[test]
    fn proxy_reads_an_edit_while_both_server_blocking_threads_are_busy()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let source = root.join("index.ts");
        std::fs::write(&source, "export function before() {}\n")?;
        rift_history::fixture::commit_all(&root, "add function");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(2)
            .enable_all()
            .build()?;
        let server = runtime.block_on(repository_server(&root))?;
        let _election = publish_repository_fixture(&server, &root)?;
        let proxy = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = proxy.block_on(async {
            let upstream = tokio::time::timeout(
                STEP_MAX,
                crate::proxy::connect_serving_for_test(&root, server.product_identity()),
            ).await??;
            let (client, connection) = crate::proxy::proxied_client(
                &root, server.product_identity().clone(), upstream, vec![],
            ).await?;
            let call = |tool: &'static str, arguments| {
                let client = &client;
                async move {
                    let request = CallToolRequestParams::new(tool)
                        .with_arguments(serde_json::from_value(arguments)?);
                    let answer = client.call_tool(request).await?;
                    assert_ne!(answer.is_error, Some(true), "{answer:?}");
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                        answer.structured_content.ok_or("structured answer")?)
                }
            };
            let symbol = |name| serde_json::json!({
                "context":"worktree=.", "symbol":format!("rift://symbol/typescript/index#{name}")
            });
            let before = call("symbols", symbol("before")).await?;
            assert!(before["symbols"][0]["sources"][0]["source"].is_string());
            let mut releases = Vec::new();
            for _ in 0..2 {
                let (release, held) = std::sync::mpsc::channel::<()>();
                let (started, waiting) = tokio::sync::oneshot::channel();
                drop(runtime.spawn_blocking(move || {
                    let _ = started.send(());
                    let _ = held.recv();
                }));
                releases.push(release);
                tokio::time::timeout(STEP_MAX, waiting).await??;
            }
            std::fs::write(&source, "export function birch() {}\nexport function caller() { birch(); }\n")?;
            let reads = tokio::time::timeout(STEP_MAX, async {
                let after = call("symbols", symbol("birch")).await?;
                let address = after["symbols"][0]["sources"][0]["source"]
                    .as_str().ok_or("edited symbol")?;
                let text = call("sources", serde_json::json!({"source":address})).await?;
                assert!(text.to_string().contains("function birch"), "{text}");
                let change = call("change", serde_json::json!({"from":"revision=HEAD"})).await?;
                assert!(change.to_string().contains("birch"), "{change}");
                let mut incoming = symbol("birch");
                incoming["direction"] = serde_json::json!("in");
                let edges = call("edges", incoming).await?;
                assert!(edges.to_string().contains("#caller"), "{edges}");
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
            }).await;
            drop(releases);
            client.cancel().await?;
            connection.await??;
            reads?
        });
        server.stop.cancel();
        let (_deadline, stopped) = runtime.block_on(server.stopped(STEP_MAX));
        stopped?;
        result.map_err(|error| error as Box<dyn std::error::Error>)
    }

    fn recorded_lock(server: &HttpServer) -> ServerLock {
        ServerLock {
            port: server.port(),
            token: server.token().to_owned(),
            pid: std::process::id(),
            identity: server.product_identity().clone(),
            server: server.server_configuration(),
            root: None,
            namespace: None,
        }
    }

    /// Lets the proxy adopt a fixture whose repository server runs without background indexing.
    fn publish_repository_fixture(
        server: &HttpServer,
        main: &Path,
    ) -> Result<crate::ElectionGuard, rift_error::RiftError> {
        let state = crate::repository::serving_state_directory(main);
        let election = crate::election::claim_state_directory(&state)?;
        election.publish(&recorded_lock(server))?;
        Ok(election)
    }

    /// The source of every function the worktree `context` names holds, asked on `client`
    /// through a `tools/call` with that context. Only functions are asked, so the page of
    /// rows holds every one of them.
    async fn context_sources(
        client: &rmcp::Peer<rmcp::RoleClient>,
        context: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        let arguments = serde_json::json!({
            "query": "SELECT ?source { ?symbol a :Symbol . ?element a :SyntaxElement; :of ?symbol; :source ?source FILTER(STRSTARTS(?source, \"pub fn\")) }",
            "context": context,
        });
        let answer = client
            .call_tool(
                CallToolRequestParams::new("search").with_arguments(
                    arguments
                        .as_object()
                        .cloned()
                        .ok_or("tool arguments must be an object")?,
                ),
            )
            .await?;
        // A refusal, such as the index still preparing, answers its text in place of
        // sources, so the caller asks again and reports it past its deadline.
        if answer.is_error == Some(true) {
            return Ok(vec![format!("refusal: {:?}", answer.content)]);
        }
        Ok(answer
            .structured_content
            .as_ref()
            .and_then(|content| content["answer"]["bindings"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|row| row["source"]["value"].as_str())
            .map(str::to_owned)
            .collect())
    }

    /// Asserts that `sources` hold the function `own` and nothing of the function `other`.
    fn assert_reads(sources: &[String], own: &str, other: &str, context: &str) {
        assert!(
            sources
                .iter()
                .any(|source| *source == format!("pub fn {own}() {{}}"))
                && !sources.iter().any(|source| source.contains(other)),
            "{context} reads the worktree that holds {own}: {sources:?}"
        );
    }

    /// The text and the first source address of a `symbols` read of `cedar` in the
    /// worktree `agent-a`.
    async fn live_address(
        client: &rmcp::Peer<rmcp::RoleClient>,
        context: &str,
    ) -> Result<(String, String), Box<dyn std::error::Error + Send + Sync>> {
        let answer = client
            .call_tool(
                CallToolRequestParams::new("symbols").with_arguments(
                    serde_json::json!({
                        "symbol": "rift://symbol/rust/workspace_fixture#cedar",
                        "context": context,
                    })
                    .as_object()
                    .cloned()
                    .ok_or("tool arguments must be an object")?,
                ),
            )
            .await?;
        let text = answer
            .content
            .first()
            .and_then(|block| block.as_text())
            .map(|block| block.text.clone())
            .unwrap_or_default();
        let address = answer
            .structured_content
            .as_ref()
            .and_then(|structured| structured["symbols"][0]["sources"][0]["source"].as_str())
            .ok_or_else(|| format!("a source address: {text}"))?
            .to_owned();
        Ok((text, address))
    }

    /// The text of a `symbols` read of `cedar` without context, from a Codex client whose
    /// working folder is `folder`.
    async fn codex_answer(
        client: &rmcp::Peer<rmcp::RoleClient>,
        folder: &Path,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let cwd = reqwest::Url::from_directory_path(folder)
            .map_err(|()| "an absolute folder is a file URI")?;
        let mut params = CallToolRequestParams::new("symbols").with_arguments(
            serde_json::json!({"symbol": "rift://symbol/rust/workspace_fixture#cedar"})
                .as_object()
                .cloned()
                .ok_or("tool arguments must be an object")?,
        );
        params.meta = Some(rmcp::model::RequestMetaObject::from(
            serde_json::json!({"codex/sandbox-state-meta": {"sandboxCwd": cwd.as_str()}})
                .as_object()
                .cloned()
                .ok_or("metadata must be an object")?,
        ));
        let answer = client.call_tool(params).await?;
        Ok(answer
            .content
            .first()
            .and_then(|block| block.as_text())
            .map(|block| block.text.clone())
            .unwrap_or_default())
    }

    /// The text `address` reads on a new proxy connection to `server` at `main`.
    async fn read_on_another_connection(
        server: &HttpServer,
        main: &Path,
        address: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let upstream =
            crate::proxy::connect_serving_for_test(main, server.product_identity()).await?;
        let (other, other_connection) =
            crate::proxy::proxied_client(main, server.product_identity().clone(), upstream, vec![])
                .await?;
        let resource = other
            .peer()
            .read_resource(rmcp::model::ReadResourceRequestParams::new(address))
            .await?;
        let [
            rmcp::model::ResourceContents::TextResourceContents {
                text: read_text, ..
            },
        ] = resource.contents.as_slice()
        else {
            return Err(format!("text bytes at {address}").into());
        };
        let read_text = read_text.clone();
        other.cancel().await?;
        other_connection.await??;
        Ok(read_text)
    }

    /// Counts the tool-list changes a client gets outside a `subscriptions/listen` stream.
    #[derive(Clone, Default)]
    struct ToolListChanges(Arc<std::sync::atomic::AtomicUsize>);

    impl rmcp::ClientHandler for ToolListChanges {
        async fn on_tool_list_changed(
            &self,
            _context: rmcp::service::NotificationContext<rmcp::RoleClient>,
        ) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Asserts that `stream` carries one tool-list change with its own subscription id, and
    /// no second one for longer than a look at the checkouts takes to come round.
    async fn assert_hears_one_change(
        stream: &mut rmcp::service::Subscription,
        what: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use rmcp::model::{GetMeta as _, ServerNotification};
        let heard = tokio::time::timeout(Duration::from_secs(30), stream.next())
            .await
            .map_err(|_| format!("{what}: no notification"))??
            .ok_or_else(|| format!("{what}: the stream ended: {:?}", stream.end()))?;
        assert!(
            matches!(heard, ServerNotification::ToolListChangedNotification(_)),
            "{what}: {heard:?}"
        );
        assert_eq!(
            heard.get_meta().subscription_id().as_ref(),
            Some(stream.id()),
            "{what}"
        );
        let second = tokio::time::timeout(Duration::from_secs(3), stream.next()).await;
        assert!(
            second.is_err(),
            "{what}: one crossing is one change: {second:?}"
        );
        Ok(())
    }

    /// Asserts that a client which leaves its open streams ends them: each open stream is
    /// one more that waits for a change of `checkouts`.
    async fn assert_left_streams_end(
        peer: &rmcp::service::Peer<rmcp::RoleClient>,
        filter: &rmcp::model::SubscriptionFilter,
        checkouts: &crate::checkout_watch::CheckoutWatch,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        const STREAMS: usize = 8;
        let reached = |wanted: usize| async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                while checkouts.waiting() != wanted {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .map_err(|_| format!("{} wait for a change, not {wanted}", checkouts.waiting()))
        };
        let others = checkouts.waiting();
        let mut streams = Vec::with_capacity(STREAMS);
        for _ in 0..STREAMS {
            streams.push(peer.listen(filter.clone()).await?);
        }
        reached(others + STREAMS).await?;
        drop(streams);
        reached(others).await?;
        Ok(())
    }

    /// A client on the 2026-07-28 protocol hears of the tool list on its
    /// `subscriptions/listen` stream, over HTTP and through the proxy: the acknowledgement
    /// first, then one change when a second checkout appears and one when it goes. A stream
    /// that asks for something else stays silent, and a client that opened with
    /// `initialize` gets the same changes on its connection. A client that leaves its
    /// streams, and a server that stops, end them.
    #[tokio::test]
    async fn a_listening_client_hears_each_crossing_of_the_checkout_count()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use rmcp::ClientServiceExt as _;
        use rmcp::model::SubscriptionFilter;
        use std::sync::atomic::Ordering::SeqCst;
        let _log = diagnostic_log()?;
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path()).map_err(|error| error.to_string())?;
        let server = repository_server(&main)
            .await
            .map_err(|error| error.to_string())?;
        let _election = publish_repository_fixture(&server, &main)?;
        let connected = || crate::proxy::connect_serving_for_test(&main, server.product_identity());
        let direct = connected().await?;
        let (half, connection) = crate::proxy::proxied_connection(
            &main,
            server.product_identity().clone(),
            connected().await?,
            vec![],
        )
        .await?;
        let on_connection = ToolListChanges::default();
        let proxied = Box::pin(on_connection.clone().serve_with_lifecycle(
            half,
            rmcp::ClientLifecycleMode::Discover {
                preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
            },
        ))
        .await?;
        let (half, earlier_connection) = crate::proxy::proxied_connection(
            &main,
            server.product_identity().clone(),
            connected().await?,
            vec![],
        )
        .await?;
        let earlier_changes = ToolListChanges::default();
        let earlier = Box::pin(earlier_changes.clone().serve(half)).await?;

        let tools = SubscriptionFilter::builder().tools_list_changed().build();
        let prompts = SubscriptionFilter::builder().prompts_list_changed().build();
        let mut over_http = direct.peer().listen(tools.clone()).await?;
        let mut through_proxy = proxied.peer().listen(tools.clone()).await?;
        let mut silent_http = direct.peer().listen(prompts.clone()).await?;
        let mut silent_proxy = proxied.peer().listen(prompts).await?;
        assert_eq!(over_http.acknowledged(), &tools);
        assert_eq!(through_proxy.acknowledged(), &tools);
        assert_eq!(silent_http.acknowledged(), &SubscriptionFilter::default());
        assert_eq!(silent_proxy.acknowledged(), &SubscriptionFilter::default());

        let agent = main.join(".claude/worktrees/agent-a");
        let agent_path = agent.to_str().ok_or("temporary path is UTF-8")?;
        for (crossing, arguments) in [
            (
                "added",
                vec!["worktree", "add", "-q", "--detach", agent_path],
            ),
            ("removed", vec!["worktree", "remove", "--force", agent_path]),
        ] {
            let before = earlier_changes.0.load(SeqCst);
            rift_history::fixture::git(&main, &arguments);
            tokio::try_join!(
                assert_hears_one_change(&mut over_http, crossing),
                assert_hears_one_change(&mut through_proxy, crossing),
            )?;
            assert_eq!(
                earlier_changes.0.load(SeqCst),
                before + 1,
                "{crossing}: an `initialize` client gets one change on its connection"
            );
        }
        assert_eq!(
            on_connection.0.load(SeqCst),
            0,
            "a client on the 2026-07-28 protocol gets no change outside its stream"
        );
        for silent in [&mut silent_http, &mut silent_proxy] {
            let heard = tokio::time::timeout(Duration::from_millis(100), silent.next()).await;
            assert!(heard.is_err(), "a prompts stream stays silent: {heard:?}");
        }

        let checkouts = crate::checkout_watch::CheckoutWatch::of(&main).await;
        for peer in [direct.peer(), proxied.peer()] {
            assert_left_streams_end(peer, &tools, &checkouts).await?;
        }
        drop(checkouts);

        proxied.cancel().await?;
        earlier.cancel().await?;
        connection.await??;
        earlier_connection.await??;
        server.stop.cancel();
        let ended = tokio::time::timeout(Duration::from_secs(30), over_http.next()).await?;
        assert!(
            !matches!(ended, Ok(Some(_))),
            "a stopped server ends the stream: {ended:?}"
        );
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Two calls on one proxy connection, one with the context `worktree=.` and one with
    /// `worktree=agent-a`, are served at once, and each answer holds the files of the
    /// worktree its context names.
    #[tokio::test]
    async fn two_calls_on_one_connection_read_the_worktrees_their_contexts_name()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let _log = diagnostic_log()?;
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path()).map_err(|error| error.to_string())?;
        std::fs::write(
            main.join("Cargo.toml"),
            "[package]\nname='workspace_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        rift_history::fixture::commit_all(&main, "add package manifest");
        let agent = main.join(".claude/worktrees/agent-a");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                agent.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        std::fs::write(agent.join("lib.rs"), "pub fn cedar() {}\n")?;
        let server = repository_server(&main)
            .await
            .map_err(|error| error.to_string())?;
        let _election = publish_repository_fixture(&server, &main)?;
        let upstream =
            crate::proxy::connect_serving_for_test(&main, server.product_identity()).await?;
        let (client, connection) = crate::proxy::proxied_client(
            &main,
            server.product_identity().clone(),
            upstream,
            vec![],
        )
        .await?;
        let peer = client.peer();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let (main_sources, agent_sources) = loop {
            let (main_sources, agent_sources) = tokio::try_join!(
                context_sources(peer, "worktree=."),
                context_sources(peer, "worktree=agent-a"),
            )?;
            let holds =
                |sources: &[String], text: &str| sources.iter().any(|source| source == text);
            if (holds(&main_sources, "pub fn amber() {}")
                && holds(&agent_sources, "pub fn cedar() {}"))
                || tokio::time::Instant::now() >= deadline
            {
                break (main_sources, agent_sources);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_reads(&main_sources, "amber", "cedar", "worktree=.");
        assert_reads(&agent_sources, "cedar", "amber", "worktree=agent-a");
        for path in [&agent, &agent.join("lib.rs")] {
            let context = format!("worktree={}", path.display());
            let path_sources = context_sources(peer, &context).await?;
            assert_reads(&path_sources, "cedar", "amber", &context);
        }
        let (text, address) = live_address(
            peer,
            &format!("worktree={}", agent.join("lib.rs").display()),
        )
        .await?;
        assert!(text.contains("context: worktree=agent-a\n"), "{text}");
        let codex = codex_answer(peer, &agent).await?;
        assert!(codex.contains("context: worktree=agent-a\n"), "{codex}");
        assert!(
            rift_protocol::identity::SourceAddress::parse(&address)?.selector("worktree")
                == Some("agent-a")
                && text.contains(&address),
            "a live address names its worktree: {text}"
        );
        // The address handed to another connection reads the same file.
        let read_text = read_on_another_connection(&server, &main, &address).await?;
        assert!(
            read_text.contains("pub fn cedar() {}"),
            "{address} reads the file of agent-a: {read_text}"
        );
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        assert_eq!(
            retained_workspaces(registry).await.0,
            {
                let mut roots = vec![main.clone(), std::fs::canonicalize(&agent)?];
                roots.sort();
                roots
            },
            "one connection reads both worktrees"
        );
        client.cancel().await?;
        connection.await??;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Two calls on one proxy connection with the contexts `worktree=.&profile=docs` and
    /// `worktree=agent-a&profile=docs` are served at once through the profile's backend, and
    /// each answer holds the profile files of the worktree its context names.
    #[tokio::test]
    async fn two_profile_calls_on_one_connection_read_the_profile_of_their_worktrees()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        const MANIFEST: &str =
            "[package]\nname='workspace_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n";
        let _log = diagnostic_log()?;
        let directory = tempfile::tempdir()?;
        let main = std::fs::canonicalize(directory.path())?;
        crate::server::hermetic_workspace(&main, "\n[profiles.docs]\nroot = 'docs'\n")?;
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        std::fs::write(main.join("Cargo.toml"), MANIFEST)?;
        std::fs::create_dir(main.join("docs"))?;
        std::fs::write(main.join("docs/lib.rs"), "pub fn birch() {}\n")?;
        std::fs::write(main.join("docs/Cargo.toml"), MANIFEST)?;
        rift_history::fixture::init(&main);
        rift_history::fixture::commit_all(&main, "add workspace and profile sources");
        let linked_parent = tempfile::tempdir()?;
        let agent = linked_parent.path().join("agent-a");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                agent.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        let agent = std::fs::canonicalize(&agent)?;
        std::fs::write(agent.join("docs/lib.rs"), "pub fn spruce() {}\n")?;
        let server = repository_server(&main)
            .await
            .map_err(|error| error.to_string())?;
        let _election = publish_repository_fixture(&server, &main)?;
        let upstream =
            crate::proxy::connect_serving_for_test(&main, server.product_identity()).await?;
        let docs_upstream =
            crate::proxy::connect_serving_for_test(&main.join("docs"), server.product_identity())
                .await?;
        let (client, connection) = crate::proxy::proxied_client(
            &main,
            server.product_identity().clone(),
            upstream,
            vec![("docs", docs_upstream)],
        )
        .await?;
        let peer = client.peer();

        let holds = |sources: &[String], text: &str| sources.iter().any(|source| source == text);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let (main_sources, agent_sources) = loop {
            let (main_sources, agent_sources) = tokio::try_join!(
                context_sources(peer, "worktree=.&profile=docs"),
                context_sources(peer, "worktree=agent-a&profile=docs"),
            )?;
            if (holds(&main_sources, "pub fn birch() {}")
                && holds(&agent_sources, "pub fn spruce() {}"))
                || tokio::time::Instant::now() >= deadline
            {
                break (main_sources, agent_sources);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(
            holds(&main_sources, "pub fn birch() {}")
                && !main_sources.iter().any(|source| source.contains("spruce")),
            "worktree=.&profile=docs reads the main worktree's profile: {main_sources:?}"
        );
        assert!(
            holds(&agent_sources, "pub fn spruce() {}")
                && !agent_sources.iter().any(|source| source.contains("birch")),
            "worktree=agent-a&profile=docs reads agent-a's profile: {agent_sources:?}"
        );
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let retained = retained_workspaces(registry).await.0;
        assert!(
            retained.contains(&main.join("docs")) && retained.contains(&agent.join("docs")),
            "one connection reads the profile of both worktrees: {retained:?}"
        );
        client.cancel().await?;
        connection.await??;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Three worktrees are synced at once: each sync is accepted, none is refused, and
    /// each ends as asked, one build after another through the collection lane. A second
    /// round on the indexed worktrees runs through the same line.
    #[tokio::test]
    async fn three_concurrent_syncs_are_accepted_and_each_ends()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_protocol::lock::{IndexJobState, IndexSyncMode, IndexSyncRequest};

        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let second_parent = tempfile::tempdir()?;
        let second = add_linked_worktree(&main, second_parent.path())?;
        let server = repository_server(&main).await?;
        let lock = recorded_lock(&server);
        for mode in [IndexSyncMode::Initial, IndexSyncMode::Full] {
            let mut accepted = Vec::new();
            for root in [&linked, &main, &second] {
                let status = crate::request_index_sync(
                    &lock,
                    root,
                    IndexSyncRequest {
                        mode,
                        max_revisions: Some(1),
                    },
                )
                .await
                .map_err(|failure| failure.to_string())?;
                assert_eq!(
                    status.position.is_some(),
                    status.state == IndexJobState::Queued,
                    "a sync names its place exactly while it is queued: {status:?}"
                );
                accepted.push((root, status));
            }
            for (root, mut status) in accepted {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
                while !status.state.ended() {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(format!("the sync of {} did not end", root.display()).into());
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    status = crate::read_index_sync(&lock, root, status.id)
                        .await
                        .map_err(|failure| failure.to_string())?;
                    assert_eq!(
                        status.position.is_some(),
                        status.state == IndexJobState::Queued,
                        "a sync names its place exactly while it is queued: {status:?}"
                    );
                }
                assert_eq!(
                    (status.state, &status.failure),
                    (IndexJobState::Succeeded, &None),
                    "the sync of {} ends as asked: {status:?}",
                    root.display()
                );
            }
        }
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    #[tokio::test]
    async fn a_queued_sync_reports_the_configuration_it_found_on_its_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_protocol::lock::{IndexJobState, IndexSyncMode, IndexSyncRequest};

        let _log = diagnostic_log()?;
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let warm = changes_between(&server, (&linked, &main)).await?;
        assert_ne!(warm.is_error, Some(true), "{warm:?}");
        let lock = recorded_lock(&server);
        let turn = crate::collection_gate::test_hold::hold(&main);
        let request = IndexSyncRequest {
            mode: IndexSyncMode::Initial,
            max_revisions: Some(1),
        };
        let mut status = crate::request_index_sync(&lock, &main, request)
            .await
            .map_err(|failure| failure.to_string())?;
        assert_eq!(status.state, IndexJobState::Queued, "{status:?}");
        let file = main.join("rift.toml");
        std::fs::write(&file, "[server]\nnum_worker = 2\n")?;
        drop(turn);
        tokio::time::timeout(Duration::from_secs(30), async {
            while !status.state.ended() {
                tokio::time::sleep(Duration::from_millis(20)).await;
                status = crate::read_index_sync(&lock, &main, status.id)
                    .await
                    .map_err(|failure| failure.to_string())?;
            }
            Ok::<_, String>(())
        })
        .await??;
        assert_eq!(status.state, IndexJobState::Failed, "{status:?}");
        let failure = status.failure.ok_or("sync failure")?;
        let problem = failure.configuration.ok_or("configuration diagnostic")?;
        assert_eq!(problem.path, file.to_string_lossy());
        assert_eq!(problem.key.as_deref(), Some("server.num_worker"));
        assert_eq!((problem.diagnostic.line, problem.diagnostic.column), (2, 1));
        assert!(
            problem
                .accepted
                .as_deref()
                .is_some_and(|keys| keys.contains("limits"))
        );
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Three worktrees are synced at once while the main worktree's build, which takes
    /// several turns, keeps the collection lane: the two linked worktrees, which build as
    /// overlays of it, answer queued, the one asked last first, no request is refused, and
    /// all three end done, the held one first.
    #[tokio::test]
    async fn syncs_over_the_build_limit_queue() -> Result<(), Box<dyn std::error::Error>> {
        use rift_protocol::lock::{IndexJobState, IndexSyncMode, IndexSyncRequest};

        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let second_parent = tempfile::tempdir()?;
        let second = add_linked_worktree(&main, second_parent.path())?;
        let third_parent = tempfile::tempdir()?;
        let third = add_linked_worktree(&main, third_parent.path())?;
        let server = repository_server(&main).await?;
        let lock = recorded_lock(&server);
        let request = || IndexSyncRequest {
            mode: IndexSyncMode::Initial,
            max_revisions: Some(1),
        };

        let held = crate::collection_gate::test_hold::hold_after_first_turn(&main);
        let first = crate::request_index_sync(&lock, &main, request())
            .await
            .map_err(|failure| failure.to_string())?;
        // The first build keeps the lane once its first turn is over and its next waits.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !crate::collection_gate::test_hold::blocked(&main) {
            if tokio::time::Instant::now() >= deadline {
                return Err("the held sync must take the lane and wait for its next turn".into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Each queued sync stays held until its turn, so each end is observed alone.
        let second_held = crate::collection_gate::test_hold::hold(&second);
        let third_held = crate::collection_gate::test_hold::hold(&third);
        let mut line = vec![(&main, first)];
        // Asked worktrees go newest first: both answer place 1, and the one asked last
        // runs before the one asked earlier (rank in `CollectionGate::place`).
        let second_status = crate::request_index_sync(&lock, &second, request())
            .await
            .map_err(|failure| failure.to_string())?;
        assert_eq!(
            (second_status.state, second_status.position),
            (IndexJobState::Queued, Some(1)),
            "{second_status:?}"
        );
        let third_status = crate::request_index_sync(&lock, &third, request())
            .await
            .map_err(|failure| failure.to_string())?;
        assert_eq!(
            (third_status.state, third_status.position),
            (IndexJobState::Queued, Some(1)),
            "{third_status:?}"
        );
        line.push((&third, third_status));
        line.push((&second, second_status));
        let accepted = line;

        // Each end is awaited while the syncs behind it stay unended: the order is the line.
        for (turn, hold) in [held, third_held, second_held].into_iter().enumerate() {
            drop(hold);
            let (root, status) = &accepted[turn];
            let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
            loop {
                let read = crate::read_index_sync(&lock, root, status.id)
                    .await
                    .map_err(|failure| failure.to_string())?;
                if read.state.ended() {
                    assert_eq!(
                        (read.state, &read.failure),
                        (IndexJobState::Succeeded, &None),
                        "the sync of {} ends as asked: {read:?}",
                        root.display()
                    );
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!("the sync of {} did not end", root.display()).into());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            for (behind, behind_status) in &accepted[turn + 1..] {
                let read = crate::read_index_sync(&lock, behind, behind_status.id)
                    .await
                    .map_err(|failure| failure.to_string())?;
                assert!(
                    !read.state.ended(),
                    "{} ended before its turn: {read:?}",
                    behind.display()
                );
            }
        }
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// One process serves the main worktree and a linked worktree, each with its own
    /// `local` scope and tree revision, and a sync handed to it for one worktree ends
    /// without a refusal while the other is served.
    #[tokio::test]
    async fn a_sync_in_one_worktree_is_served_while_another_worktree_is_served()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_protocol::lock::{IndexJobState, IndexSyncMode, IndexSyncRequest};

        let _log = diagnostic_log()?;
        let (_main_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let lock = recorded_lock(&server);

        let amber = repository_symbol(&server, &main, "amber").await?;
        let cedar = repository_symbol(&server, &linked, "cedar").await?;
        assert_ne!(
            amber.revision, cedar.revision,
            "each worktree answers from its own folder"
        );
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        assert_eq!(
            retained_workspaces(registry).await.0,
            {
                let mut roots = vec![main.clone(), linked.clone()];
                roots.sort();
                roots
            },
            "one process retains both worktrees"
        );

        let refused = crate::request_index_sync(
            &lock,
            &main,
            IndexSyncRequest {
                mode: IndexSyncMode::Initial,
                max_revisions: Some(0),
            },
        )
        .await;
        let refused = refused
            .err()
            .ok_or("a revision limit of zero must be refused")?;
        assert!(refused.to_string().contains("422"), "{refused}");

        // Both syncs are asked at once: each is taken, queued or running, and each ends.
        let mut accepted = Vec::new();
        for root in [&linked, &main] {
            let request = IndexSyncRequest {
                mode: IndexSyncMode::Initial,
                max_revisions: Some(1),
            };
            let status = crate::request_index_sync(&lock, root, request)
                .await
                .map_err(|failure| failure.to_string())?;
            assert_eq!(
                status.position.is_some(),
                status.state == IndexJobState::Queued,
                "a sync names its place exactly while it is queued: {status:?}"
            );
            accepted.push((root, status));
        }
        for (root, mut status) in accepted {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            while !status.state.ended() {
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!("the sync of {} did not end", root.display()).into());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                status = crate::read_index_sync(&lock, root, status.id)
                    .await
                    .map_err(|failure| failure.to_string())?;
            }
            assert_eq!(
                (status.state, &status.failure),
                (IndexJobState::Succeeded, &None),
                "the sync of {} is served: {status:?}",
                root.display()
            );
        }
        let status = crate::request_status(&lock, &linked)
            .await
            .ok_or("the server answers its status")?;
        assert!(
            status.index.is_some(),
            "the status names the index of the worktree it was asked for"
        );
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Asks the fresh `server` for syncs of the workspace at `root`: a body one byte over the
    /// bound answers `413`, one that is no accepted sync request `422`, and a valid one of
    /// exactly the bound starts the server's first sync, so no refused request started one.
    /// A request without the token is refused before its body counts.
    async fn assert_sync_body_bound(
        server: &HttpServer,
        root: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::index_sync::SYNC_REQUEST_BYTES_MAX;
        use reqwest::StatusCode;

        // The server may close the connection of a refused body, so none is reused.
        let client = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()?;
        let url = format!(
            "http://127.0.0.1:{}{}",
            server.port(),
            super::INDEX_SYNC_PATH
        );
        let post = |token: &str, body: String| {
            crate::served_jobs::for_workspace(client.post(&url), root)
                .bearer_auth(token)
                .body(body)
                .send()
        };
        // Trailing spaces keep the JSON valid, so the length alone decides.
        let sized = |length: usize| {
            let request = r#"{"mode":"initial","max_revisions":1}"#;
            format!("{request:<length$}")
        };

        let unauthorized = post("another token", sized(SYNC_REQUEST_BYTES_MAX + 1)).await?;
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let oversized = post(server.token(), sized(SYNC_REQUEST_BYTES_MAX + 1)).await?;
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
        for invalid in ["{}", r#"{"mode":"initial","max_revisions":0}"#] {
            let refused = post(server.token(), invalid.to_owned()).await?;
            assert_eq!(
                refused.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{invalid}"
            );
        }

        let accepted = post(server.token(), sized(SYNC_REQUEST_BYTES_MAX)).await?;
        assert_eq!(accepted.status(), StatusCode::ACCEPTED);
        let mut status: rift_protocol::lock::IndexSyncStatus =
            serde_json::from_slice(&accepted.bytes().await?)?;
        assert_eq!(status.id, 1, "a refused request starts no sync: {status:?}");
        let lock = recorded_lock(server);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !status.state.ended() {
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("the accepted sync did not end: {status:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            status = crate::read_index_sync(&lock, root, status.id)
                .await
                .map_err(|failure| failure.to_string())?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_repository_server_bounds_the_body_of_a_sync_request()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let server = repository_server(&root).await?;
        assert_sync_body_bound(&server, &root).await?;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    #[tokio::test]
    async fn a_workspace_server_bounds_the_body_of_a_sync_request()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let server =
            crate::http::serve_http(&root, CancellationToken::new(), TokenCheck::Required).await?;
        assert_sync_body_bound(&server, &root).await?;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Waits up to `window` for the server's stop, and answers whether it stopped.
    async fn stops_within(server: &HttpServer, window: Duration) -> bool {
        tokio::time::timeout(window, server.stop.cancelled())
            .await
            .is_ok()
    }

    /// The server reads `rift.toml` of the main worktree only: an uncommitted `[server]` edit
    /// in a linked worktree restarts nothing, and the same edit in the main worktree stops
    /// the server with the restart marked.
    #[tokio::test]
    async fn only_the_main_worktree_rift_toml_restarts_the_server()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let quiet = super::CONFIGURATION_WATCH_TICK * 4 + super::CONFIGURATION_SETTLE * 2;

        std::fs::write(linked.join("rift.toml"), "[server]\nlimits.cpu = 3\n")?;
        assert!(
            !stops_within(&server, quiet).await,
            "a linked worktree's rift.toml restarts nothing"
        );
        assert!(!server.restart().requested());

        std::fs::write(main.join("rift.toml"), "[server]\nlimits.cpu = 3\n")?;
        assert!(
            stops_within(&server, Duration::from_secs(10)).await,
            "the main worktree's uncommitted edit stops the server"
        );
        assert!(server.restart().requested(), "the stop is a restart");
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// A `[providers.history]` table in the main worktree restarts the server when one of its
    /// values changed: its default written out beside another `[providers]` table does not.
    #[tokio::test]
    async fn only_a_changed_history_value_restarts_the_server()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let quiet = super::CONFIGURATION_WATCH_TICK * 4 + super::CONFIGURATION_SETTLE * 2;
        let revisions = rift_protocol::configuration::HISTORY_REVISIONS_DEFAULT;

        std::fs::write(
            main.join("rift.toml"),
            format!(
                "[providers.history]\nmax_revisions = {revisions}\n\n\
                 [providers.syntax]\nmax_syntax_elements = 5000000\n"
            ),
        )?;
        assert!(
            !stops_within(&server, quiet).await,
            "an equal history table and a live providers table restart nothing"
        );
        assert!(!server.restart().requested());

        std::fs::write(
            main.join("rift.toml"),
            "[providers.history]\nmax_revisions = 7\n",
        )?;
        assert!(
            stops_within(&server, Duration::from_secs(10)).await,
            "a changed history value stops the server"
        );
        assert!(server.restart().requested(), "the stop is a restart");
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The main worktree's `rift.toml` the holds of these tests hold.
    const HELD: &str = "[server]\nlimits.cpu = 3\n";

    /// A main worktree edit that leaves every server-start property as it was, that leaves
    /// the file invalid, or that `rift config set --no-restart` held, restarts nothing; a
    /// live edit written right after a held one keeps the hold.
    #[tokio::test]
    async fn a_live_invalid_or_held_main_edit_restarts_nothing()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let quiet = super::CONFIGURATION_WATCH_TICK * 4 + super::CONFIGURATION_SETTLE * 2;

        std::fs::write(main.join("rift.toml"), "[source]\nexclude = [\"vendor\"]\n")?;
        assert!(
            !stops_within(&server, quiet).await,
            "a live table restarts nothing"
        );
        std::fs::write(main.join("rift.toml"), "[server]\nworkspaces = \"many\"\n")?;
        assert!(
            !stops_within(&server, quiet).await,
            "an invalid file restarts nothing"
        );
        // The hold comes first, as `rift config set --no-restart` publishes it.
        crate::repository::hold_configuration(&main, std::process::id(), HELD)?;
        std::fs::write(main.join("rift.toml"), HELD)?;
        // A live edit that follows before the watch reads the file keeps the hold.
        std::fs::write(
            main.join("rift.toml"),
            "[server]\nlimits.cpu = 3\n\n[source]\nexclude = [\"vendor\"]\n",
        )?;
        assert!(
            !stops_within(&server, quiet).await,
            "a held edit, and a live edit after it, restart nothing"
        );
        assert!(!server.restart().requested());

        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The parsed values decide: a comment, another order of the keys, and a default written
    /// out restart nothing, and neither does a value the running server takes over.
    #[tokio::test]
    async fn an_edit_that_leaves_the_startup_values_equal_restarts_nothing()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let file = main.join("rift.toml");
        std::fs::write(&file, "[server]\nlimits.cpu = 3\ntimeouts.idle = \"20m\"\n")?;
        let server = repository_server(&main).await?;
        let quiet = super::CONFIGURATION_WATCH_TICK * 4 + super::CONFIGURATION_SETTLE * 2;

        for (case, text) in [
            (
                "a comment and another order of the keys",
                "# fewer workers\n[server]\ntimeouts.idle = \"20m\"\nlimits.cpu = 3\n",
            ),
            (
                "an equal duration in another unit",
                "[server]\ntimeouts.idle = \"1200s\"\nlimits.cpu = 3\n",
            ),
            (
                "a value the running server takes over",
                "[server]\ntimeouts.idle = \"25m\"\nlimits.cpu = 3\n",
            ),
        ] {
            std::fs::write(&file, text)?;
            assert!(!stops_within(&server, quiet).await, "{case}");
            assert!(!server.restart().requested(), "{case}");
        }

        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Waits until the settings of `server` satisfy `reached`.
    async fn settings_reach(
        server: &HttpServer,
        reached: impl Fn(&rift_protocol::configuration::ServerConfiguration) -> bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut changes = server.settings.subscribe();
        tokio::time::timeout(Duration::from_secs(10), changes.wait_for(&reached))
            .await
            .map_err(|_| "the server did not take the edited values over")??;
        Ok(())
    }

    /// The running server takes over its limits and timeouts, and keeps every value in force
    /// while the file is invalid.
    #[tokio::test]
    async fn the_running_server_takes_over_limits_and_timeouts()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let file = main.join("rift.toml");
        let server = repository_server(&main).await?;
        let registry = Arc::clone(
            server
                .repository_workspaces
                .as_ref()
                .ok_or("a repository server holds its registry")?,
        );
        let edited = "[server]\nworkspaces = 3\ntimeouts.idle = \"20m\"\n\
                      timeouts.index = \"7s\"\ntimeouts.symbols = \"1250ms\"\n";
        let in_force = || {
            assert_eq!(registry.settings.workspaces(), 3);
            assert_eq!(
                registry.settings.current().timeouts.symbols.milliseconds(),
                1_250
            );
            assert_eq!(registry.settings.idle_timeout(), Duration::from_mins(20));
            assert_eq!(
                registry.settings.readiness_timeout(),
                Duration::from_secs(7)
            );
        };

        std::fs::write(&file, edited)?;
        settings_reach(&server, |now| now.workspaces == 3).await?;
        in_force();
        let quiet = super::CONFIGURATION_WATCH_TICK * 4 + super::CONFIGURATION_SETTLE * 2;
        std::fs::write(&file, "[server\nworkspaces = 4\n")?;
        assert!(
            !stops_within(&server, quiet).await,
            "an invalid file keeps the server"
        );
        in_force();

        std::fs::write(&file, edited.replace("workspaces = 3", "workspaces = 5"))?;
        settings_reach(&server, |now| now.workspaces == 5).await?;
        assert!(!server.restart().requested());
        assert!(!server.stop.is_cancelled(), "the same server runs on");

        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The server of a folder outside Git takes the same values over.
    #[tokio::test]
    async fn the_server_of_a_folder_takes_over_its_timeouts()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = std::fs::canonicalize(directory.path())?;
        crate::server::hermetic_workspace(&root, "")?;
        std::fs::write(root.join("lib.rs"), "pub fn amber() {}\n")?;
        let server =
            crate::http::serve_http(&root, CancellationToken::new(), TokenCheck::Required).await?;

        std::fs::write(
            root.join("rift.toml"),
            "[server]\ntimeouts.idle = \"20m\"\nlimits.cpu = 3\n",
        )?;
        settings_reach(&server, |now| now.timeouts.idle.milliseconds() == 1_200_000).await?;
        assert_ne!(
            server.server_configuration().limits.cpu,
            3,
            "the worker pools keep their size"
        );
        assert!(!server.stop.is_cancelled());

        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// A lowered idle timeout ends a server that was idle under the longer one.
    #[tokio::test]
    async fn a_lowered_idle_timeout_applies_to_the_running_server()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;

        std::fs::write(main.join("rift.toml"), "[server]\ntimeouts.idle = \"1s\"\n")?;
        assert!(
            stops_within(&server, Duration::from_secs(20)).await,
            "the new idle timeout ends the server"
        );
        assert!(!server.restart().requested(), "an idle stop is no restart");
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The watch reads a file only once its state stood still: a file written again during
    /// the first wait takes a second one. The clock is paused, so the waits are exact.
    #[tokio::test(start_paused = true)]
    async fn a_file_written_twice_is_read_after_it_stood_still()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let file = root.join("rift.toml");
        let stop = CancellationToken::new();
        std::fs::write(&file, "")?;
        let emptied = crate::validation::configuration_file_state(root);
        std::fs::write(&file, "[server]\nlimits.cpu = 3\n")?;
        let written = crate::validation::configuration_file_state(root);

        let started = tokio::time::Instant::now();
        let settled = super::configuration_settled(root, emptied, &stop).await;
        assert_eq!(settled.as_ref(), Some(&written));
        assert!(started.elapsed() >= super::CONFIGURATION_SETTLE * 2);

        let started = tokio::time::Instant::now();
        let settled = super::configuration_settled(root, written.clone(), &stop).await;
        assert_eq!(settled.as_ref(), Some(&written));
        assert!(started.elapsed() < super::CONFIGURATION_SETTLE * 2);

        stop.cancel();
        let ended = super::configuration_settled(root, written, &stop).await;
        assert_eq!(ended, None);
        Ok(())
    }

    /// An empty file and a missing one stand still longer than a written one, and a file
    /// written meanwhile is read as soon as it stood still itself.
    #[tokio::test(start_paused = true)]
    async fn an_empty_or_missing_file_waits_for_the_save_that_fills_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let file = root.join("rift.toml");
        let stop = CancellationToken::new();
        let missing = crate::validation::configuration_file_state(root);
        std::fs::write(&file, "")?;
        let emptied = crate::validation::configuration_file_state(root);

        let started = tokio::time::Instant::now();
        let settled = super::configuration_settled(root, emptied.clone(), &stop).await;
        assert_eq!(settled.as_ref(), Some(&emptied));
        assert!(started.elapsed() >= super::CONFIGURATION_EMPTY_SETTLE);

        std::fs::remove_file(&file)?;
        let started = tokio::time::Instant::now();
        let settled = super::configuration_settled(root, missing.clone(), &stop).await;
        assert_eq!(settled.as_ref(), Some(&missing));
        assert!(started.elapsed() >= super::CONFIGURATION_EMPTY_SETTLE);

        let started = tokio::time::Instant::now();
        let save = async {
            tokio::time::sleep(super::CONFIGURATION_SETTLE * 5).await;
            std::fs::write(&file, "[server]\nlimits.cpu = 3\n")
        };
        let (settled, saved) =
            tokio::join!(super::configuration_settled(root, missing, &stop), save);
        saved?;
        assert!(settled.is_some_and(|settled| settled.holds_text()));
        assert!(started.elapsed() < super::CONFIGURATION_EMPTY_SETTLE);

        // Text that comes after more waits than a file that never stands still gets has its own
        // time to finish: the file was missing first and empty then.
        std::fs::remove_file(&file)?;
        let missing = crate::validation::configuration_file_state(root);
        let (emptied, filled) = (
            super::CONFIGURATION_SETTLE * 13 / 2,
            super::CONFIGURATION_SETTLE * 6,
        );
        let started = tokio::time::Instant::now();
        let save = async {
            tokio::time::sleep(emptied).await;
            std::fs::write(&file, "")?;
            tokio::time::sleep(filled).await;
            std::fs::write(&file, "[server]\nlimits.cpu = 4\n")
        };
        let (settled, saved) =
            tokio::join!(super::configuration_settled(root, missing, &stop), save);
        saved?;
        assert!(settled.is_some_and(|settled| settled.holds_text()));
        assert!(started.elapsed() >= emptied + filled + super::CONFIGURATION_SETTLE);
        Ok(())
    }

    /// A save that empties the file and writes it later neither restarts the server nor takes
    /// a value from it.
    #[tokio::test]
    async fn a_file_left_empty_during_its_save_keeps_the_server()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let file = main.join("rift.toml");
        std::fs::write(&file, "[server]\nlimits.cpu = 3\nworkspaces = 3\n")?;
        let server = repository_server(&main).await?;
        let mut changes = server.settings.subscribe();

        std::fs::write(&file, "")?;
        assert!(
            !stops_within(&server, super::CONFIGURATION_SETTLE * 2).await,
            "the emptied file waits for its text"
        );
        std::fs::write(&file, "[server]\nlimits.cpu = 3\nworkspaces = 5\n")?;
        tokio::time::timeout(Duration::from_secs(10), changes.changed()).await??;
        assert_eq!(
            changes.borrow().workspaces,
            5,
            "the first values taken over are those of the finished save"
        );
        assert!(!server.restart().requested());
        assert!(!server.stop.is_cancelled());

        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Text that comes after the server took the empty file for defaults is read like any
    /// edit: a value that applies at once ends at the text, without a restart.
    #[tokio::test]
    async fn text_that_comes_after_the_wait_replaces_the_defaults()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let file = main.join("rift.toml");
        std::fs::write(&file, "[server]\nworkspaces = 3\n")?;
        let server = repository_server(&main).await?;
        settings_reach(&server, |now| now.workspaces == 3).await?;

        std::fs::write(&file, "")?;
        let defaults = rift_protocol::configuration::ServerConfiguration::default().workspaces;
        settings_reach(&server, |now| now.workspaces == defaults).await?;
        std::fs::write(&file, "[server]\nworkspaces = 5\n")?;
        settings_reach(&server, |now| now.workspaces == 5).await?;
        assert!(!server.restart().requested());
        assert!(!server.stop.is_cancelled());

        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The same for a value the server reads when it starts: one restart for the empty file,
    /// one for its text, and the server after them keeps the values of the text.
    #[tokio::test]
    async fn text_that_comes_after_the_wait_costs_two_restarts_at_most()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let file = main.join("rift.toml");
        std::fs::write(&file, HELD)?;

        for text in ["", HELD] {
            let server = repository_server(&main).await?;
            std::fs::write(&file, text)?;
            assert!(
                stops_within(&server, Duration::from_secs(10)).await,
                "the server restarts for {text:?}"
            );
            assert!(server.restart().requested(), "the stop is a restart");
            let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
            stopped?;
        }

        let server = repository_server(&main).await?;
        assert_eq!(server.server_configuration().limits.cpu, 3);
        let quiet = super::CONFIGURATION_WATCH_TICK * 4 + super::CONFIGURATION_SETTLE * 2;
        assert!(
            !stops_within(&server, quiet).await,
            "the finished file restarts nothing"
        );
        assert!(!server.restart().requested());
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// A `rift config set` that ended before its own restart leaves the restart to the
    /// server's watch.
    #[tokio::test]
    async fn a_command_that_ends_before_its_restart_leaves_it_to_the_server()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;

        crate::repository::hold_configuration_until_restart(&main, std::process::id(), HELD)?;
        std::fs::write(main.join("rift.toml"), HELD)?;
        assert!(
            !stops_within(&server, super::CONFIGURATION_COMMAND_RESTART / 2).await,
            "the command has its time to restart the server"
        );
        assert!(
            stops_within(&server, Duration::from_secs(10)).await,
            "the server restarts itself after that time"
        );
        assert!(server.restart().requested(), "the stop is a restart");
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// An edit of the main worktree's `rift.toml` reaches the readiness timeout of a linked
    /// worktree's requests; the linked worktree's own `[server]` table does not.
    #[tokio::test]
    async fn a_linked_worktree_follows_the_main_worktree_settings()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        std::fs::write(
            linked.join("rift.toml"),
            "[server]\ntimeouts.index = \"3s\"\n",
        )?;
        let server = repository_server(&main).await?;
        repository_symbol(&server, &linked, "cedar").await?;
        let registry = Arc::clone(
            server
                .repository_workspaces
                .as_ref()
                .ok_or("a repository server holds its registry")?,
        );
        let cell = registry
            .workspaces
            .lock()
            .await
            .get(&linked)
            .cloned()
            .ok_or("the linked worktree is held")?;
        let worktree = cell.get().ok_or("the linked worktree is built")?;
        assert_eq!(
            worktree.server.readiness_timeout().await,
            registry.settings.readiness_timeout()
        );

        std::fs::write(
            main.join("rift.toml"),
            "[server]\ntimeouts.index = \"7s\"\n",
        )?;
        settings_reach(&server, |now| now.timeouts.index.milliseconds() == 7_000).await?;
        assert_eq!(
            worktree.server.readiness_timeout().await,
            Duration::from_secs(7)
        );

        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// A hold published before its `rift.toml` write stays pending while the watch reads a
    /// live edit made before it: the held file that follows restarts nothing.
    #[tokio::test]
    async fn a_hold_read_before_its_file_keeps_the_settings_once_the_file_holds_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let quiet = super::CONFIGURATION_WATCH_TICK * 4 + super::CONFIGURATION_SETTLE * 2;

        std::fs::write(main.join("rift.toml"), "[source]\nexclude = [\"vendor\"]\n")?;
        crate::repository::hold_configuration(&main, std::process::id(), HELD)?;
        // The watch reads the live edit with the hold in place before the held file lands.
        tokio::time::sleep(super::CONFIGURATION_WATCH_TICK * 4).await;
        std::fs::write(main.join("rift.toml"), HELD)?;
        assert!(
            !stops_within(&server, quiet).await,
            "a hold read before its file keeps the settings once the file holds it"
        );
        assert!(!server.restart().requested());

        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Two consecutive --no-restart commands. The watch first sees the file of
    /// the first command while the second has replaced only its hold.
    #[tokio::test]
    async fn consecutive_holds_keep_the_server_while_the_next_file_is_pending()
    -> Result<(), Box<dyn std::error::Error>> {
        const NEXT: &str = "[server]\nlimits.cpu = 5\n";
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let quiet = super::CONFIGURATION_WATCH_TICK * 4 + super::CONFIGURATION_SETTLE * 2;
        let path = main.join("rift.toml");
        crate::repository::hold_configuration(&main, std::process::id(), HELD)?;
        std::fs::write(&path, HELD)?;
        let pending = crate::repository::hold_configuration(&main, std::process::id(), NEXT)?
            .ok_or("the second command holds its write")?;
        assert!(
            !stops_within(&server, quiet).await,
            "the watch paired the first file with the second hold"
        );
        std::fs::write(&path, NEXT)?;
        drop(pending);
        assert!(!stops_within(&server, quiet).await);
        assert!(!server.restart().requested());

        // The watch still acts on the next unheld edit.
        std::fs::write(path, HELD)?;
        assert!(stops_within(&server, Duration::from_secs(10)).await);
        assert!(server.restart().requested());
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// A hold activates when a read finds the file at its values, keeps the settings through
    /// live edits and through a newer pending hold, and ends at the first read away from it.
    #[test]
    fn held_settings_keep_a_hold_from_the_read_that_finds_its_values() {
        let started = vec![serde_json::json!(1)];
        let held = vec![serde_json::json!(3)];
        let other = vec![serde_json::json!(5)];
        let hold_of =
            |settings: &Vec<serde_json::Value>, seconds| crate::repository::ConfigurationHold {
                server: std::process::id(),
                written: std::time::UNIX_EPOCH + Duration::from_secs(seconds),
                settings: settings.clone(),
                command_restarts: false,
            };
        let mut watch = super::HeldSettings::new(Some(started.clone()));

        // Published before the file: pending while the file holds the started values.
        assert!(!watch.restarts(Some(started.clone()), Some(hold_of(&held, 1))));
        assert!(!watch.restarts(Some(held.clone()), Some(hold_of(&held, 1))));
        // A newer hold, still pending, leaves the active one in place.
        assert!(!watch.restarts(Some(held.clone()), Some(hold_of(&other, 2))));
        assert!(!watch.restarts(Some(other.clone()), Some(hold_of(&other, 2))));
        // Away from the active hold: it ends, and the file back at its values restarts.
        assert!(!watch.restarts(Some(started.clone()), Some(hold_of(&other, 2))));
        assert!(watch.restarts(Some(other.clone()), Some(hold_of(&other, 2))));
        assert!(watch.restarts(Some(held), None));
        assert!(
            !watch.restarts(None, None),
            "an invalid file restarts nothing"
        );
    }

    /// A hold ends with the process it was written for and with an edit that moves a
    /// server-start value away from it: a hold written for another process restarts, and a
    /// main worktree edit back to values held earlier restarts.
    #[tokio::test]
    async fn a_hold_ends_with_its_process_and_with_an_edit_away_from_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let quiet = super::CONFIGURATION_WATCH_TICK * 4 + super::CONFIGURATION_SETTLE * 2;

        // A replaced server: the hold names the process before it.
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        crate::repository::hold_configuration(&main, std::process::id().wrapping_add(1), HELD)?;
        std::fs::write(main.join("rift.toml"), HELD)?;
        assert!(
            stops_within(&server, Duration::from_secs(10)).await,
            "a hold written for another process keeps nothing"
        );
        assert!(server.restart().requested(), "the stop is a restart");
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;

        // The same server: held values, an edit back to the started ones, then the held
        // values again.
        let (_main_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        crate::repository::hold_configuration(&main, std::process::id(), HELD)?;
        std::fs::write(main.join("rift.toml"), HELD)?;
        assert!(
            !stops_within(&server, quiet).await,
            "a held edit restarts nothing"
        );
        std::fs::write(main.join("rift.toml"), "# defaults\n")?;
        assert!(
            !stops_within(&server, quiet).await,
            "an edit back to the started values restarts nothing"
        );
        std::fs::write(main.join("rift.toml"), "[server]\nlimits.cpu = 3\n")?;
        assert!(
            stops_within(&server, Duration::from_secs(10)).await,
            "an edit back to values held earlier restarts"
        );
        assert!(server.restart().requested(), "the stop is a restart");
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Moves the modification time of every one of `files` below `root` a minute back,
    /// so the Git index written after them is never racy and each clean file names its
    /// blob.
    fn settle(root: &Path, files: &[&str]) -> std::io::Result<()> {
        for file in files {
            std::fs::File::options()
                .write(true)
                .open(root.join(file))?
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))?;
        }
        Ok(())
    }

    /// Builds the tree at `root` with no peer and compares what `index` holds with it:
    /// files, edges, lexical rows, and warnings.
    async fn assert_holds_what_a_cold_build_holds(
        index: &rift_index::WorkspaceIndex,
        root: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cold_root = root.to_path_buf();
        let cold = tokio::task::spawn_blocking(move || {
            rift_index::WorkspaceIndex::build(
                &cold_root,
                rift_index::WorkspaceIndexLimits::default(),
                &rift_core::SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
            )
        })
        .await??;
        assert_eq!(index.file_count(), cold.file_count());
        assert_eq!(
            index
                .static_uses()
                .map(|used| format!("{used:?}"))
                .collect::<Vec<_>>(),
            cold.static_uses()
                .map(|used| format!("{used:?}"))
                .collect::<Vec<_>>(),
            "the index beside a peer holds the uses a cold build of the worktree holds"
        );
        assert_eq!(
            index.index_documents(),
            cold.index_documents(),
            "and the lexical rows"
        );
        assert_eq!(index.warnings(), cold.warnings());
        Ok(())
    }

    /// The files [`main_and_edited_linked_worktree`] commits.
    const EDITED_WORKTREE_FILES: [&str; 6] = [
        "Cargo.toml",
        "lib.rs",
        "steady.rs",
        "wide.rs",
        "notes.txt",
        "rift.toml",
    ];

    /// A main worktree and a linked one that changed `lib.rs` alone, with every file
    /// settled: the two temporary folders, then the two roots.
    fn main_and_edited_linked_worktree() -> Result<
        (
            tempfile::TempDir,
            tempfile::TempDir,
            std::path::PathBuf,
            std::path::PathBuf,
        ),
        Box<dyn std::error::Error>,
    > {
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path())?;
        std::fs::write(
            main.join("Cargo.toml"),
            "[package]\nname='workspace_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(main.join("steady.rs"), "pub fn steady() {}\n")?;
        std::fs::write(main.join("wide.rs"), "pub fn wide() {}\n")?;
        std::fs::write(main.join("notes.txt"), "Notes.\n")?;
        settle(&main, &EDITED_WORKTREE_FILES)?;
        rift_history::fixture::commit_all(&main, "add the shared files");
        let linked_parent = tempfile::tempdir()?;
        let linked = add_linked_worktree(&main, linked_parent.path())?;
        settle(&linked, &EDITED_WORKTREE_FILES)?;
        rift_history::fixture::git(&linked, &["update-index", "--refresh"]);
        std::fs::write(linked.join("lib.rs"), "pub fn cedar() {}\n")?;
        Ok((directory, linked_parent, main, linked))
    }

    /// As [`main_and_edited_linked_worktree`], over a tree large enough that a few changed
    /// files stay an overlay of the main worktree's index.
    fn main_and_edited_linked_worktree_of_many_files() -> Result<
        (
            tempfile::TempDir,
            tempfile::TempDir,
            std::path::PathBuf,
            std::path::PathBuf,
        ),
        Box<dyn std::error::Error>,
    > {
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path())?;
        std::fs::write(
            main.join("Cargo.toml"),
            "[package]\nname='workspace_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(main.join("wide.rs"), "pub fn wide() {}\n")?;
        let mut files = vec![
            "Cargo.toml".to_owned(),
            "lib.rs".to_owned(),
            "wide.rs".to_owned(),
        ];
        files.push("rift.toml".to_owned());
        for number in 0..24 {
            let name = format!("extra{number}.rs");
            std::fs::write(main.join(&name), format!("pub fn extra{number}() {{}}\n"))?;
            files.push(name);
        }
        let files = files.iter().map(String::as_str).collect::<Vec<_>>();
        settle(&main, &files)?;
        rift_history::fixture::commit_all(&main, "add the shared files");
        let linked_parent = tempfile::tempdir()?;
        let linked = add_linked_worktree(&main, linked_parent.path())?;
        settle(&linked, &files)?;
        rift_history::fixture::git(&linked, &["update-index", "--refresh"]);
        std::fs::write(linked.join("lib.rs"), "pub fn cedar() {}\n")?;
        Ok((directory, linked_parent, main, linked))
    }

    /// The linked worktree read and parsed `lib.rs` alone: every other file is the one the
    /// main worktree holds, and the index is what a cold build of the linked tree holds.
    async fn assert_linked_read_only_the_changed_file(
        server: &HttpServer,
        main: &Path,
        linked: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let mut indexes = Vec::new();
        for root in [main, linked] {
            let cell = registry
                .workspaces
                .lock()
                .await
                .get(root)
                .cloned()
                .ok_or("both worktrees are served")?;
            let workspace = cell.get().ok_or("both worktrees are built")?;
            indexes.push(workspace.server.published_index().await);
        }
        let [main_index, linked_index] = indexes.as_slice() else {
            return Err("two indexes".into());
        };

        assert!(
            linked_index.base().is_some(),
            "the linked worktree's index is an overlay of the main worktree's"
        );
        assert!(
            linked_index.symbols("amber")?.is_empty(),
            "the linked worktree answers for its own tree"
        );
        assert_eq!(linked_index.file_count(), main_index.file_count());
        assert_eq!(
            linked_index.sources_shared_with(main_index),
            linked_index.file_count() - 1,
            "every source but the changed one is the file the main worktree parsed"
        );
        let content = |index: &rift_index::WorkspaceIndex, path: &str| {
            let path = rift_core::ProjectPath::new(path).ok()?;
            Some(index.text_file(&path)?.content().as_ptr())
        };
        for unchanged in ["Cargo.toml", "steady.rs", "wide.rs", "notes.txt"] {
            assert_eq!(
                content(linked_index, unchanged).ok_or("the linked worktree holds the file")?,
                content(main_index, unchanged).ok_or("the main worktree holds the file")?,
                "{unchanged} was taken from the main worktree, not read"
            );
        }
        assert_ne!(
            content(linked_index, "lib.rs"),
            content(main_index, "lib.rs"),
            "the changed file was read"
        );
        assert_holds_what_a_cold_build_holds(linked_index, linked).await
    }

    /// A linked worktree admitted beside the main worktree prepares its index from the
    /// main one's: it reads only the file it changed, parses only that file, and still
    /// answers for its own tree.
    #[tokio::test]
    async fn a_worktree_admitted_beside_another_reads_only_the_files_that_differ()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        assert_linked_read_only_the_changed_file(&server, &main, &linked).await?;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The published index of the served worktree at `root`.
    async fn served_index(
        server: &HttpServer,
        root: &Path,
    ) -> Result<Arc<rift_index::WorkspaceIndex>, Box<dyn std::error::Error>> {
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let cell = registry
            .workspaces
            .lock()
            .await
            .get(root)
            .cloned()
            .ok_or("the worktree is served")?;
        let workspace = cell.get().ok_or("the worktree is built")?;
        Ok(workspace.server.published_index().await)
    }

    /// When the main worktree commits, a linked worktree that lies over its index rebases
    /// onto the new publication: it answers for the commit it holds, takes the files the
    /// commit changed from the new base, and the base it held is freed.
    #[tokio::test]
    async fn a_worktree_rebases_onto_main_when_main_commits()
    -> Result<(), Box<dyn std::error::Error>> {
        a_worktree_rebases_once(|main| rift_history::fixture::commit_all(main, "main moves")).await
    }

    /// The branch of the main worktree moves after `git commit` released `index.lock`, so its
    /// move alone rebases the linked worktree.
    #[tokio::test]
    async fn a_worktree_rebases_onto_main_when_only_the_branch_moves()
    -> Result<(), Box<dyn std::error::Error>> {
        a_worktree_rebases_once(|main| {
            rift_history::fixture::commit_moving_the_branch_alone(
                main,
                "main moves",
                &["wide.rs", "fresh.rs"],
            );
        })
        .await
    }

    /// Serves an edited linked worktree over the main worktree's index, edits two files of the
    /// main worktree, runs `commit` there, and waits until the linked worktree rebased.
    async fn a_worktree_rebases_once(
        commit: impl FnOnce(&Path),
    ) -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) =
            main_and_edited_linked_worktree_of_many_files()?;
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        let (old_base, old_revision) = {
            let linked_index = served_index(&server, &linked).await?;
            let base = linked_index
                .base()
                .ok_or("the linked worktree lies over the main worktree's index")?;
            (Arc::downgrade(base.index()), base.index().tree_revision())
        };

        // Main uncommitted edit: its own index publishes and no worktree rebases.
        std::fs::write(main.join("wide.rs"), "pub fn maple() {}\n")?;
        std::fs::write(main.join("fresh.rs"), "pub fn fresh() {}\n")?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while served_index(&server, &main)
            .await?
            .symbols("maple")?
            .is_empty()
        {
            if tokio::time::Instant::now() >= deadline {
                return Err("the main worktree did not publish its edit".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            old_base.upgrade().is_some(),
            "an uncommitted edit of main rebases no worktree"
        );

        // Main commits; the linked worktree checks the changed file out of that commit.
        commit(&main);
        let commit = rift_history::Repository::open(&main)?
            .resolve("HEAD")?
            .commit_id();
        rift_history::fixture::git(&linked, &["checkout", &commit, "--", "wide.rs"]);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let linked_index = served_index(&server, &linked).await?;
            let rebased = linked_index
                .base()
                .is_some_and(|base| base.index().tree_revision() != old_revision);
            if rebased && old_base.upgrade().is_none() && !linked_index.symbols("maple")?.is_empty()
            {
                assert!(
                    linked_index.symbols("fresh")?.is_empty(),
                    "the linked worktree holds no file main added"
                );
                assert!(
                    !linked_index.symbols("cedar")?.is_empty(),
                    "the linked worktree keeps its own edit"
                );
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "the linked worktree did not rebase: base={:?} base_alive={}",
                    linked_index.base().map(|base| base.index().tree_revision()),
                    old_base.upgrade().is_some()
                )
                .into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The symbols a search answers on the worktree at `root`, `input`
    /// naming the retrieval input: `query` for ranked text, `pattern` for a regex;
    async fn searched_sources(
        server: &HttpServer,
        root: &Path,
        (input, text): (&str, &str),
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&std::fs::canonicalize(root)?.to_string_lossy())?,
        );
        let service = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
        let statement = format!(
            "SELECT ?name {{ SERVICE :search {{ ?hit :{input} '{text}'; :target 'symbol'; :symbol ?symbol . ?symbol :name ?name }} }}"
        );
        let context = worktree_context(root)?;
        let response = service
            .call_tool(
                CallToolRequestParams::new("search").with_arguments(
                    serde_json::json!({"query": statement, "context": context})
                        .as_object()
                        .cloned()
                        .ok_or("tool arguments must be an object")?,
                ),
            )
            .await?;
        if response.is_error == Some(true) {
            return Err(format!("search refused: {:?}", response.content).into());
        }
        let mut sources = response
            .structured_content
            .as_ref()
            .and_then(|content| content["answer"]["bindings"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|row| row["name"]["value"].as_str())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        sources.sort();
        sources.dedup();
        Ok(sources)
    }

    /// Whether a search of `text` on the worktree at `root` answers the declaration `text`
    /// names.
    async fn searched_declaration(
        server: &HttpServer,
        root: &Path,
        (input, text): (&str, &str),
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let sources = searched_sources(server, root, (input, text)).await?;
        Ok(sources.iter().any(|name| name == text))
    }

    /// A search of a linked worktree's overlay finds a pattern that only its changed file
    /// holds, and finds none from a file the worktree deleted; the main worktree answers
    /// the other way round. Ranked text and regex search both read the stored rows of the
    /// worktree over the main worktree's.
    #[tokio::test]
    async fn a_worktree_searches_its_changed_and_deleted_files_over_the_main_ones()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        std::fs::remove_file(linked.join("wide.rs"))?;
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        let linked_index = {
            let cell = server
                .repository_workspaces
                .as_ref()
                .ok_or("repository server must retain its workspace registry")?
                .workspaces
                .lock()
                .await
                .get(&linked)
                .cloned()
                .ok_or("the linked worktree is served")?;
            cell.get()
                .ok_or("the linked worktree is built")?
                .server
                .published_index()
                .await
        };
        assert!(
            linked_index.base().is_some(),
            "the linked worktree is an overlay"
        );

        for input in ["query", "pattern"] {
            // The stored rows of the worktree land after its index is published.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while !searched_declaration(&server, &linked, (input, "cedar")).await? {
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!("{input}: the changed file was never found").into());
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            assert!(
                !searched_declaration(&server, &main, (input, "cedar")).await?,
                "{input}: a pattern of the worktree's changed file is not found in main"
            );
            assert!(
                searched_declaration(&server, &main, (input, "wide")).await?,
                "{input}: main finds the file the worktree deleted"
            );
            assert!(
                !searched_declaration(&server, &linked, (input, "wide")).await?,
                "{input}: a pattern of a file the worktree deleted is not found there"
            );
        }
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// A linked worktree admitted before the main worktree derives its whole index, and the
    /// main worktree still builds whole: no worktree is the base of another. A second
    /// linked worktree then lays its index over the main worktree's, and the first one, which
    /// lies near it, gives up its own for it in the background.
    #[tokio::test]
    async fn a_worktree_admitted_before_the_main_one_leaves_main_whole()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        let second = linked_parent.path().join("second");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                second.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        let second = std::fs::canonicalize(second)?;
        rift_history::fixture::settle_worktree(&second, EDITED_WORKTREE_FILES);
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        assert!(
            served_index(&server, &linked).await?.base().is_none(),
            "the worktree admitted first has no main index to lie over"
        );
        let _ = repository_symbol(&server, &main, "amber").await?;
        let _ = repository_symbol(&server, &second, "amber").await?;
        let main_index = served_index(&server, &main).await?;
        assert!(
            main_index.base().is_none(),
            "the main worktree builds whole"
        );
        let second_index = served_index(&server, &second).await?;
        let base = second_index
            .base()
            .ok_or("the second linked worktree is an overlay")?;
        assert_eq!(
            base.index().tree_revision(),
            main_index.tree_revision(),
            "its base is the main worktree's index, not the first linked worktree's"
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let linked_index = loop {
            let index = served_index(&server, &linked).await?;
            if index
                .base()
                .is_some_and(|base| base.index().tree_revision() == main_index.tree_revision())
            {
                break index;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("the worktree admitted first kept its whole index".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(
            !linked_index.symbols("cedar")?.is_empty(),
            "the worktree admitted first keeps its own edit"
        );
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The first question about a linked worktree has its commit prepared, whatever it asks,
    /// so its first comparison finds the commit.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn the_first_question_about_a_worktree_prepares_its_commit()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let cell = registry
            .workspaces
            .lock()
            .await
            .get(&linked)
            .cloned()
            .ok_or("the linked worktree stays retained")?;
        let workspace = cell.get().ok_or("the linked worktree is built")?;
        let head = rift_history::Repository::open(&linked)?
            .resolve("HEAD")?
            .commit_id();
        let prepared = async {
            while !workspace.server.published_reads().await.holds_commit(&head) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), prepared).await?;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The answer of `change` between the live files of `linked` and those of `main`, asked of
    /// the server of `main`.
    async fn changes_between(
        server: &HttpServer,
        roots: (&Path, &Path),
    ) -> Result<rmcp::model::CallToolResult, Box<dyn std::error::Error>> {
        comparison(server, roots, "change").await
    }

    async fn comparison(
        server: &HttpServer,
        (linked, main): (&Path, &Path),
        tool: &'static str,
    ) -> Result<rmcp::model::CallToolResult, Box<dyn std::error::Error>> {
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&main.to_string_lossy())?,
        );
        let service = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
        let arguments = if tool == "change" {
            serde_json::json!({
                "from": worktree_context(main)?,
                "to": worktree_context(linked)?,
            })
        } else {
            serde_json::json!({"change": {"from": {"worktree": main}, "to": {"worktree": linked}}})
        };
        let arguments = arguments.as_object().cloned().ok_or("an object")?;
        let request = CallToolRequestParams::new(tool).with_arguments(arguments);
        Ok(service.call_tool(request).await?)
    }

    #[tokio::test]
    async fn a_ready_peer_leaves_the_serving_index_its_whole_wait()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        let file = main.join("rift.toml");
        let mut settings = std::fs::read_to_string(&file)?;
        settings.push_str("\n[server.timeouts]\nindex='5s'\nchange='300ms'\nsearch='300ms'\n");
        std::fs::write(file, settings)?;
        let server = repository_server(&main).await?;
        let warm = changes_between(&server, (&linked, &main)).await?;
        assert_ne!(warm.is_error, Some(true), "{warm:?}");
        let registry = server.repository_workspaces.as_ref().ok_or("repository")?;
        let (asked, _activity) = registry.server_for(&main).await?.ok_or("served")?;
        asked.delay_capture(Duration::from_millis(450));
        for tool in ["change", "search_retrieval"] {
            let answer = comparison(&server, (&linked, &main), tool).await?;
            assert_ne!(answer.is_error, Some(true), "{tool}: {answer:?}");
            let content = answer.structured_content.ok_or("comparison")?;
            assert!(content.to_string().contains("cedar"), "{tool}: {content}");
        }
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_failed_background_save_releases_the_unread_worktree()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_edited_linked_worktree()?;
        let server = repository_server(&main).await?;
        let registry = server.repository_workspaces.as_ref().ok_or("registry")?;
        let wanted = crate::worktree_indexing::wanted(&main, 2)?
            .into_iter()
            .find(|entry| entry.root() == linked)
            .ok_or("linked")?
            .measured()?;
        wanted.store(crate::index_management::WorktreeState::Indexing { percent: 99 })?;
        let saving = std::sync::atomic::AtomicBool::new(false);
        registry
            .index_saving(&wanted, async |_| {
                saving.store(true, std::sync::atomic::Ordering::Release);
                rift_error::errors::server::read_cancelled().fail()
            })
            .await
            .map_err(|(_, message)| message)?;
        assert!(saving.load(std::sync::atomic::Ordering::Acquire));
        let row = crate::index_management::worktree_states(&main)?
            .into_iter()
            .find(|entry| entry.root == linked)
            .ok_or("linked")?;
        assert_eq!(
            row.state,
            crate::index_management::WorktreeState::NotIndexed
        );
        assert!(!registry.indexed_places().await.contains(&linked));
        stop_server(server).await?;
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_read_during_background_release_opens_before_shutdown_finishes()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_edited_linked_worktree()?;
        let server = repository_server(&main).await?;
        let registry = server.repository_workspaces.as_ref().ok_or("registry")?;
        let cell = registry
            .workspace_cell(&linked, asked())
            .await
            .map_err(|(_, message)| message)?;
        let workspace = cell
            .get_or_try_init(|| registry.build_workspace(linked.clone()))
            .await
            .map_err(|(_, message)| message)?;
        let held = workspace.log_consumer.lock().await;
        let wanted = crate::worktree_indexing::wanted(&main, 2)?
            .into_iter()
            .find(|entry| entry.root() == linked)
            .ok_or("linked")?
            .measured()?;
        let (indexed, read) = tokio::join!(registry.index_in_background(&wanted), async {
            tokio::time::timeout(STEP_MAX, workspace.stop.cancelled()).await?;
            let result = tokio::time::timeout(
                Duration::from_millis(1_500),
                repository_sources(&server, &linked),
            )
            .await;
            drop(held);
            result?
        });
        indexed.map_err(|(_, message)| message)?;
        assert_eq!(read?["sources"][0]["text"], "pub fn cedar() {}");
        stop_server(server).await?;
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn memory_release_finishes_after_the_request_leaves()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_edited_linked_worktree()?;
        let server = repository_server(&main).await?;
        let registry = server.repository_workspaces.as_ref().ok_or("registry")?;
        let cell = registry
            .workspace_cell(&linked, asked())
            .await
            .map_err(|(_, message)| message)?;
        let workspace = cell
            .get_or_try_init(|| registry.build_workspace(linked.clone()))
            .await
            .map_err(|(_, message)| message)?;
        let held = workspace.log_consumer.lock().await;
        let releasing = Arc::clone(registry);
        let read = tokio::spawn(async move { releasing.release_for_memory().await });
        tokio::time::timeout(STEP_MAX, workspace.stop.cancelled()).await?;
        read.abort();
        let _ = read.await;
        drop(held);
        tokio::time::timeout(Duration::from_secs(3), async {
            while registry
                .workspaces
                .lock()
                .await
                .releasing
                .contains_key(&linked)
            {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        stop_server(server).await?;
        Ok(())
    }

    #[cfg(not(windows))]
    #[derive(Debug, PartialEq)]
    enum FirstAnswer {
        Symbols(Box<rift_protocol::mcp_symbol::SymbolsResult>),
        Sources(Box<rift_protocol::mcp_sources::SourcesToolResult>),
        Change(Box<rift_protocol::change::ChangeToolResult>),
        Edges(Box<rift_protocol::mcp_edges::EdgesToolResult>),
    }

    #[cfg(not(windows))]
    async fn first_answer(
        server: &HttpServer,
        main: &Path,
        linked: &Path,
        tool: &'static str,
        symbol: &serde_json::Value,
    ) -> Result<FirstAnswer, Box<dyn std::error::Error>> {
        match tool {
            "sources" => {
                return Ok(FirstAnswer::Sources(serde_json::from_value(
                    repository_sources(server, linked).await?,
                )?));
            }
            "change" => {
                return Ok(FirstAnswer::Change(serde_json::from_value(
                    changes_between(server, (linked, main))
                        .await?
                        .structured_content
                        .ok_or("change")?,
                )?));
            }
            _ => {}
        }
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&linked.to_string_lossy())?,
        );
        let service = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
        let args = serde_json::json!({"symbol": symbol, "context": worktree_context(linked)?});
        let answer = service
            .call_tool(
                CallToolRequestParams::new(tool)
                    .with_arguments(args.as_object().cloned().ok_or("arguments")?),
            )
            .await?;
        let value = answer.structured_content.ok_or("answer")?;
        if tool == "symbols" {
            Ok(FirstAnswer::Symbols(serde_json::from_value(value)?))
        } else {
            let edges: rift_protocol::mcp_edges::EdgesToolResult = serde_json::from_value(value)?;
            assert!(
                edges.symbols[0]
                    .edges
                    .outgoing
                    .as_ref()
                    .is_some_and(|page| page.total > 0)
            );
            Ok(FirstAnswer::Edges(Box::new(edges)))
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn stored_worktrees_answer_their_first_request() -> Result<(), Box<dyn std::error::Error>>
    {
        for tool in ["symbols", "sources", "change", "edges"] {
            let (_directory, _parent, main, linked) = main_and_edited_linked_worktree()?;
            std::fs::write(
                linked.join("lib.rs"),
                "pub fn cedar() { alder(); }\npub fn alder() {}\n",
            )?;
            let baseline = repository_server(&main).await?;
            let symbol =
                repository_symbol(&baseline, &linked, "cedar").await?.entry["symbol"].clone();
            let expected = first_answer(&baseline, &main, &linked, tool, &symbol).await?;
            stop_server(baseline).await?;
            let server = repository_server(&main).await?;
            let registry = server.repository_workspaces.as_ref().ok_or("registry")?;
            let wanted = crate::worktree_indexing::wanted(&main, 2)?
                .into_iter()
                .find(|entry| entry.root() == linked)
                .ok_or("linked")?
                .measured()?;
            let path = rift_core::ProjectPath::new("lib.rs")?;
            let mut saved = None;
            registry
                .index_saving(&wanted, async |workspace| {
                    workspace.save_background_index().await?;
                    saved = workspace
                        .published_index()
                        .await
                        .file(&path)
                        .map(|file| Arc::downgrade(file.syntax_facts()));
                    Ok(())
                })
                .await
                .map_err(|(_, message)| message)?;
            assert!(
                registry
                    .workspaces
                    .lock()
                    .await
                    .stored
                    .contains_key(&linked)
            );
            assert!(!registry.workspaces.lock().await.contains_key(&linked));
            assert!(
                crate::worktree_indexing::wanted(&main, 2)?
                    .into_iter()
                    .find(|entry| entry.root() == linked)
                    .ok_or("linked")?
                    .is_current()?
            );
            // A watcher still starting can hold the publication after the peer
            // leaves. As long as its facts live, the cache can skip the database.
            let saved = saved.ok_or("saved syntax for lib.rs")?;
            tokio::time::timeout(STEP_MAX, async {
                while saved.strong_count() > 0
                    || registry.peers.indexed_roots().await.contains(&linked)
                {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            let cache = registry.lanes.content_cache();
            let restored = cache.restored_files();
            let started = tokio::time::Instant::now();
            let actual = first_answer(&server, &main, &linked, tool, &symbol).await?;
            let elapsed = started.elapsed();
            eprintln!("{tool} answered in {elapsed:?}");
            assert!(elapsed < Duration::from_secs(1), "{tool}: {elapsed:?}");
            assert_eq!(actual, expected);
            // Sources can answer from disk while the stored publication reopens.
            // Both the answer and restoration must finish in the first second.
            tokio::time::timeout_at(started + Duration::from_secs(1), async {
                while cache.restored_files() == restored {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .map_err(|_| format!("{tool} did not restore saved facts"))?;
            assert!(cache.restored_files() > restored);
            assert!(registry.workspaces.lock().await.contains_key(&linked));
            if tool == "sources" {
                std::fs::write(
                    linked.join("lib.rs"),
                    "pub fn cedar() {}\npub fn alder() {}\n",
                )?;
                assert_eq!(
                    repository_sources(&server, &linked).await?["sources"][0]["text"],
                    "pub fn cedar() {}\npub fn alder() {}"
                );
            }
            stop_server(server).await?;
        }
        Ok(())
    }

    /// A comparison with a worktree nobody asked about opens it, as a question that names it
    /// does, and reads its published state.
    #[tokio::test]
    async fn a_comparison_opens_the_other_worktree() -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        let server = repository_server(&main).await?;
        let answer = changes_between(&server, (&linked, &main)).await?;
        assert_ne!(answer.is_error, Some(true), "{answer:?}");
        let content = answer.structured_content.ok_or("an answer")?;
        assert!(content.to_string().contains("cedar"), "{content}");
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let (roots, _states) = retained_workspaces(registry).await;
        assert!(roots.contains(&linked), "{roots:?}");
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The server of the other worktree is in use until the comparison ends, so no other
    /// worktree takes its place meanwhile.
    #[tokio::test]
    async fn a_comparison_keeps_the_other_worktree_in_use() -> Result<(), Box<dyn std::error::Error>>
    {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let opened = registry.server_for(&main).await?;
        let (asked, _activity) = opened.ok_or("the main worktree is served")?;
        let change = serde_json::from_value(serde_json::json!({"to": {"worktree": linked}}))?;
        let held = asked.held_checkouts(&change).await;
        let held = held.map_err(|failure| format!("{failure:?}"))?;
        let cell = registry.workspaces.lock().await.get(&linked).cloned();
        let cell = cell.ok_or("the linked worktree is open")?;
        let workspace = cell.get().ok_or("the linked worktree is built")?;
        assert!(workspace.activity.is_reading());
        drop(held);
        assert!(!workspace.activity.is_reading());
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// A worktree whose own server cannot be built is compared by its files, and the log says
    /// why.
    #[tokio::test]
    async fn a_comparison_reads_the_files_of_a_worktree_that_cannot_be_opened()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        let directory = crate::workspace_state_directory(
            &linked,
            &rift_protocol::identity::SymbolNamespace::Local,
        )?;
        let metrics = directory.join(rift_core::constants::METRICS_DATABASE_FILE_NAME);
        std::fs::create_dir_all(metrics)?;
        let server = repository_server(&main).await?;
        let answer = changes_between(&server, (&linked, &main)).await?;
        assert_ne!(answer.is_error, Some(true), "{answer:?}");
        let content = answer.structured_content.ok_or("an answer")?;
        assert!(content.to_string().contains("cedar"), "{content}");
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let (roots, _states) = retained_workspaces(registry).await;
        assert!(!roots.contains(&linked), "{roots:?}");
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// A comparison whose other worktree is not opened within `server.timeouts.index` is
    /// refused with that reason.
    #[tokio::test]
    async fn a_comparison_names_the_worktree_it_waited_for()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        let mut configuration = std::fs::read_to_string(main.join("rift.toml"))?;
        configuration.push_str("\n[server]\ntimeouts.index = \"2s\"\n");
        std::fs::write(main.join("rift.toml"), configuration)?;
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let turn = registry.build_gate.lock().await;
        let answer = changes_between(&server, (&linked, &main)).await?;
        drop(turn);
        assert_eq!(answer.is_error, Some(true));
        let text = &answer
            .content
            .first()
            .and_then(|block| block.as_text())
            .ok_or("the refusal names the worktree")?
            .text;
        assert!(
            text.contains(&format!(
                "the worktree {} is still being opened after 2000ms",
                linked.display()
            )),
            "{text}"
        );
        assert!(text.contains("server.timeouts.index"), "{text}");
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// `initialize` and `tools/list` on a new worktree answer while another worktree
    /// builds, with the new worktree's supervisor and history fill not started and no file
    /// of it collected; its first read starts both. Background indexing, which the server
    /// starts, is off on Windows.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn initialize_and_tools_list_on_a_new_worktree_start_no_collection()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        let server = repository_server(&main).await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        // The main worktree builds and keeps the collection lane while it is held.
        let held = crate::collection_gate::test_hold::hold(&main);
        let main_read = repository_symbol(&server, &main, "amber");
        let listing = async {
            let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
                "http://127.0.0.1:{}/api/mcp",
                server.port()
            ));
            config.auth_header = Some(server.token().to_owned());
            config.custom_headers.insert(
                HeaderName::from_static(WORKSPACE_ROOT_HEADER),
                HeaderValue::from_str(&linked.to_string_lossy())?,
            );
            let started = tokio::time::Instant::now();
            let service = tokio::time::timeout(
                STEP_MAX,
                ().serve(StreamableHttpClientTransport::from_config(config)),
            )
            .await??;
            let tools = tokio::time::timeout(STEP_MAX, service.list_tools(None))
                .await??
                .tools;
            let answered = started.elapsed();
            service.cancel().await?;
            assert!(!tools.is_empty(), "the listing names the served tools");
            let cell = registry
                .workspaces
                .lock()
                .await
                .get(&linked)
                .cloned()
                .ok_or("initialize admits the new worktree")?;
            let workspace = cell.get().ok_or("the admitted worktree is built")?;
            assert!(
                workspace.supervisor.validation.task.lock().await.is_none(),
                "initialize and tools/list start no supervisor"
            );
            assert!(
                workspace.server.history_fill_deferred(),
                "initialize and tools/list start no history analysis"
            );
            assert_eq!(
                workspace.server.published_index().await.file_count(),
                0,
                "initialize and tools/list collect no file"
            );
            drop(held);
            Ok::<_, Box<dyn std::error::Error>>(answered)
        };
        let (main_found, answered) = tokio::join!(main_read, listing);
        let answered = answered?;
        let _ = main_found?;
        rift_tracing::info!(?answered, "initialize and tools/list answered");
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        let cell = registry
            .workspaces
            .lock()
            .await
            .get(&linked)
            .cloned()
            .ok_or("the linked worktree stays retained")?;
        assert!(
            cell.get()
                .ok_or("the linked worktree is built")?
                .supervisor
                .validation
                .task
                .lock()
                .await
                .is_some(),
            "the first read starts the supervisor"
        );
        assert!(
            !cell
                .get()
                .ok_or("the linked worktree is built")?
                .server
                .history_fill_deferred(),
            "the first read starts the history fill"
        );
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// `initialize` on a new worktree answers while its native watcher start is held, the
    /// first read runs while the start still waits, and an edit made after the start reached
    /// the hold reaches the next read before the start is released.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn initialize_on_a_new_worktree_does_not_wait_for_the_watcher()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        let server = repository_server(&main).await?;
        let held = crate::validation::watcher_hold::hold(&linked);
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&linked.to_string_lossy())?,
        );
        // The hold stands until it is dropped below, so an answer proves the order.
        let service = tokio::time::timeout(
            STEP_MAX,
            ().serve(StreamableHttpClientTransport::from_config(config)),
        )
        .await
        .map_err(|_| "initialize waited for the watcher")??;
        service.cancel().await?;
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !held.reached() {
            if tokio::time::Instant::now() >= deadline {
                return Err("the watcher start never reached the hold".into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::fs::write(
            linked.join("lib.rs"),
            "pub fn cedar() {}\npub fn latecomer() {}\n",
        )?;
        let _ = repository_symbol(&server, &linked, "latecomer").await?;
        assert!(held.reached(), "the edit was read while the start was held");
        drop(held);
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// How long a read waits for the index before it refuses: the configured
    /// `server.timeouts.index` of the fixture.
    fn readiness(main: &Path) -> Duration {
        Duration::from_millis(
            crate::validation::ConfigurationState::accept(main)
                .server_configuration()
                .timeouts
                .index
                .milliseconds(),
        )
    }

    /// Admits the worktree `root` and starts its build at background priority, with no read
    /// behind it, while the turns of `root` are held. Returns once the gate holds the build
    /// waiting at background priority.
    async fn start_held_background_build(
        registry: &super::RepositoryWorkspaceRegistry,
        root: &Path,
    ) -> Result<
        (
            crate::collection_gate::test_hold::GateHold,
            crate::collection_gate::CollectionGate,
        ),
        Box<dyn std::error::Error>,
    > {
        let held = crate::collection_gate::test_hold::hold(root);
        let cell = registry
            .workspace_cell(root, asked())
            .await
            .map_err(|error| format!("{error:?}"))?;
        cell.get_or_try_init(|| registry.build_workspace(root.to_path_buf()))
            .await
            .map_err(|error| format!("{error:?}"))?;
        let workspace = cell.get().ok_or("the worktree is built")?;
        workspace.server.supervise_unasked().await;
        let gate = workspace.server.collection_gate().clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while gate.priorities(root) != [crate::collection_gate::CollectionPriority::Background] {
            if tokio::time::Instant::now() >= deadline {
                return Err("the held build must wait at background priority".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok((held, gate))
    }

    /// Twenty reads of the indexed main worktree, each answered with no refusal within the
    /// readiness timeout; the time of the slowest.
    async fn read_main_twenty_times(
        server: &HttpServer,
        main: &Path,
    ) -> Result<Duration, Box<dyn std::error::Error>> {
        let readiness = readiness(main);
        let mut slowest = Duration::ZERO;
        for _ in 0..20 {
            let started = tokio::time::Instant::now();
            let answer = repository_symbol(server, main, "amber").await?;
            let elapsed = started.elapsed();
            assert_repository_symbol(&answer, "amber")?;
            assert!(
                elapsed < readiness,
                "a read of main answered in {elapsed:?}, readiness is {readiness:?}"
            );
            slowest = slowest.max(elapsed);
        }
        Ok(slowest)
    }

    /// Stops the server and waits for it.
    async fn stop_server(server: HttpServer) -> Result<(), Box<dyn std::error::Error>> {
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// While a linked worktree's background build waits on a held turn, twenty reads of the
    /// indexed main worktree each answer within the readiness timeout with no refusal, the
    /// held build stays at background priority and collects no file meanwhile.
    #[tokio::test]
    async fn read_during_background_build_answers_within_readiness()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let (held, gate) = start_held_background_build(registry, &linked).await?;
        let slowest = read_main_twenty_times(&server, &main).await?;
        assert_eq!(
            gate.priorities(&linked),
            [crate::collection_gate::CollectionPriority::Background],
            "reads of main leave the background build where it was"
        );
        let cell = registry
            .workspaces
            .lock()
            .await
            .get(&linked)
            .cloned()
            .ok_or("the linked worktree stays retained")?;
        assert_eq!(
            cell.get()
                .ok_or("the linked worktree is built")?
                .server
                .published_index()
                .await
                .file_count(),
            0,
            "the held build is paused while the reads are answered"
        );
        drop(held);
        rift_tracing::info!(?slowest, "reads of main answered during the held build");
        stop_server(server).await
    }

    /// `initialize` for a new worktree answers while another worktree's background build is
    /// held, and the held build collects nothing until the test releases it. The order is
    /// the proof: the answer arrives inside a bounded deadline before the hold is dropped.
    /// The time of the answer includes the new worktree's watcher setup, so it is logged,
    /// not asserted.
    #[tokio::test]
    async fn initialize_during_build() -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let second_parent = tempfile::tempdir()?;
        let second = add_linked_worktree(&main, second_parent.path())?;
        let server = repository_server(&main).await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let (held, _gate) = start_held_background_build(registry, &linked).await?;
        let _ = read_main_twenty_times(&server, &main).await?;
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&second.to_string_lossy())?,
        );
        let started = tokio::time::Instant::now();
        let service = tokio::time::timeout(
            Duration::from_secs(10),
            ().serve(StreamableHttpClientTransport::from_config(config)),
        )
        .await??;
        let answered = started.elapsed();
        service.cancel().await?;
        let cell = registry
            .workspaces
            .lock()
            .await
            .get(&linked)
            .cloned()
            .ok_or("the linked worktree stays retained")?;
        assert_eq!(
            cell.get()
                .ok_or("the linked worktree is built")?
                .server
                .published_index()
                .await
                .file_count(),
            0,
            "initialize answered while the held build was still paused"
        );
        drop(held);
        rift_tracing::info!(?answered, "initialize answered during the held build");
        stop_server(server).await
    }

    /// The folders, the main root and the linked roots of [`four_worktrees`].
    #[cfg(not(windows))]
    type FourWorktrees = (
        tempfile::TempDir,
        Vec<tempfile::TempDir>,
        std::path::PathBuf,
        Vec<std::path::PathBuf>,
    );

    /// A repository of four worktrees with `workspaces = 3`: the main worktree and three
    /// linked ones whose stored activity is oldest to newest in the order returned.
    #[cfg(not(windows))]
    fn four_worktrees() -> Result<FourWorktrees, Box<dyn std::error::Error>> {
        use crate::index_management::{WorktreeRecord, worktree_states, write_worktree_record};
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path())?;
        crate::server::hermetic_workspace(&main, "[server]\nworkspaces = 3\n")?;
        std::fs::write(
            main.join("Cargo.toml"),
            "[package]\nname='workspace_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        rift_history::fixture::commit_all(&main, "limit the workspaces");
        let mut parents = Vec::new();
        let mut linked = Vec::new();
        for _ in 0..3 {
            let parent = tempfile::tempdir()?;
            linked.push(add_linked_worktree(&main, parent.path())?);
            parents.push(parent);
        }
        for (rank, root) in linked.iter().enumerate() {
            let entry = worktree_states(&main)?
                .into_iter()
                .find(|entry| entry.root == *root)
                .ok_or("the linked worktree is listed")?;
            write_worktree_record(
                &main,
                &WorktreeRecord {
                    name: entry.name,
                    created: entry.created,
                    activity: 1_000 * (u64::try_from(rank)? + 1),
                    state: entry.state,
                    built: entry.built,
                },
            )?;
        }
        Ok((directory, parents, main, linked))
    }

    /// With four worktrees and a limit of three, a raised limit indexes the worktree that had
    /// no place, with no restart and no request for it.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_raised_limit_indexes_another_worktree_without_a_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::index_management::{WorktreeState, worktree_states};
        let _log = diagnostic_log()?;
        let (_directory, _parents, main, linked) = four_worktrees()?;
        let serving = crate::repository::repository_serving(&main)
            .ok_or("the fixture is a Git repository")?;
        let server = super::serve_repository_http(
            serving,
            CancellationToken::new(),
            WorkspaceIndexLimits::default(),
            TokenCheck::Required,
            BuildCheckout::Unversioned,
        )
        .await?;
        let indexed = |root: &Path| {
            worktree_states(&main).map(|entries| {
                entries.iter().any(|entry| {
                    entry.root == root && matches!(entry.state, WorktreeState::Indexed { .. })
                })
            })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(50);
        while !(indexed(&linked[2])? && indexed(&linked[1])?) {
            assert!(tokio::time::Instant::now() < deadline, "the newest two");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!indexed(&linked[0])?, "the oldest has no place");

        let file = main.join("rift.toml");
        let text = std::fs::read_to_string(&file)?;
        assert!(text.contains("workspaces = 3"), "{text}");
        std::fs::write(&file, text.replace("workspaces = 3", "workspaces = 4"))?;
        while !indexed(&linked[0])? {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the raised limit gives the oldest a place"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!server.stop.is_cancelled(), "the same server runs on");

        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// With four worktrees and a limit of three, the main worktree and the two newest
    /// linked ones are indexed after the start with no request for them, the oldest is
    /// not, and reads of the main worktree answer within the readiness timeout meanwhile.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn the_newest_worktrees_are_indexed_after_start_without_a_request()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::index_management::{WorktreeState, worktree_states};
        let _log = diagnostic_log()?;
        let (_directory, _parents, main, linked) = four_worktrees()?;
        let serving = crate::repository::repository_serving(&main)
            .ok_or("the fixture is a Git repository")?;
        let server = super::serve_repository_http(
            serving,
            CancellationToken::new(),
            WorkspaceIndexLimits::default(),
            TokenCheck::Required,
            BuildCheckout::Unversioned,
        )
        .await?;
        let readiness = readiness(&main);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let indexed = |root: &Path| {
            worktree_states(&main).map(|entries| {
                entries.iter().any(|entry| {
                    entry.root == root && matches!(entry.state, WorktreeState::Indexed { .. })
                })
            })
        };
        loop {
            let started = tokio::time::Instant::now();
            let answer = repository_symbol(&server, &main, "amber").await?;
            assert_repository_symbol(&answer, "amber")?;
            assert!(
                started.elapsed() < readiness,
                "a read of main answered in {:?}, readiness is {readiness:?}",
                started.elapsed()
            );
            if indexed(&main)? && indexed(&linked[2])? && indexed(&linked[1])? {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the newest worktrees were not indexed: {:?}",
                worktree_states(&main)?
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            !indexed(&linked[0])?,
            "the oldest worktree is beyond the limit"
        );
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        assert!(
            !registry.workspaces.lock().await.contains_key(&linked[0]),
            "the oldest worktree was never admitted"
        );
        stop_server(server).await
    }

    /// A `HEAD` move of a worktree whose background build is held keeps its newer activity:
    /// the build's own writes do not restore the older one, so the worktree is built again
    /// at the new commit.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_head_move_during_a_held_background_build_is_built_after_it()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::index_management::{WorktreeState, worktree_states};
        let _log = diagnostic_log()?;
        let (_directory, _parents, main, linked) = four_worktrees()?;
        let target = linked[2].clone();
        let held = crate::collection_gate::test_hold::hold(&target);
        let serving = crate::repository::repository_serving(&main)
            .ok_or("the fixture is a Git repository")?;
        let server = super::serve_repository_http(
            serving,
            CancellationToken::new(),
            WorkspaceIndexLimits::default(),
            TokenCheck::Required,
            BuildCheckout::Unversioned,
        )
        .await?;
        let entry = || -> Result<_, Box<dyn std::error::Error>> {
            worktree_states(&main)?
                .into_iter()
                .find(|entry| entry.root == target)
                .ok_or_else(|| "the linked worktree is listed".into())
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        while !matches!(entry()?.state, WorktreeState::Indexing { .. }) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the held build did not start: {:?}",
                entry()?
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let before = entry()?.activity;
        std::fs::write(target.join("moved.rs"), "pub fn moved() {}\n")?;
        rift_history::fixture::commit_all(&target, "move head");
        while entry()?.activity <= before {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the head move was not noticed"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let moved = entry()?.activity;
        drop(held);
        let commit = String::from_utf8(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&target)
                .args(["rev-parse", "HEAD"])
                .output()?
                .stdout,
        )?;
        loop {
            let current = entry()?;
            assert!(
                current.activity >= moved,
                "the build restored older activity: {current:?}"
            );
            if matches!(&current.state, WorktreeState::Indexed { head: indexed, .. } if indexed == commit.trim())
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the new commit was not built: {current:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        stop_server(server).await
    }

    /// A read that has a worktree indexed stores it as indexed at its commit, with background
    /// indexing off, and a commit in it is stored too; a worktree no request names stays not
    /// indexed.
    #[tokio::test]
    async fn a_read_stores_its_worktree_as_indexed() -> Result<(), Box<dyn std::error::Error>> {
        use crate::index_management::{WorktreeState, worktree_states};
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let state = |root: &Path| -> Result<WorktreeState, Box<dyn std::error::Error>> {
            worktree_states(&main)?
                .into_iter()
                .find(|entry| entry.root == root)
                .map(|entry| entry.state)
                .ok_or_else(|| "the worktree is listed".into())
        };
        let head = || -> Result<String, Box<dyn std::error::Error>> {
            Ok(rift_history::Repository::open(&linked)?
                .resolve("HEAD")?
                .commit_id())
        };
        let answer = repository_symbol(&server, &linked, "cedar").await?;
        assert_repository_symbol(&answer, "cedar")?;
        for commit in [false, true] {
            if commit {
                rift_history::fixture::commit_all(&linked, "rename amber");
            }
            let head = head()?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let stored = state(&linked)?;
                if let WorktreeState::Indexed {
                    head: indexed,
                    symbols,
                    ..
                } = &stored
                    && *indexed == head
                {
                    assert!(*symbols > 0, "{stored:?}");
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the read worktree is not stored as indexed at {head}: {stored:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        assert_eq!(state(&main)?, WorktreeState::NotIndexed);
        stop_server(server).await
    }

    /// After a checkout the stored counts are those of the index of the new commit, not of
    /// the index served before it.
    #[tokio::test]
    async fn a_checkout_stores_the_counts_of_its_own_index()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::index_management::{WorktreeState, worktree_states};
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let head = || -> Result<String, Box<dyn std::error::Error>> {
            Ok(rift_history::Repository::open(&linked)?
                .resolve("HEAD")?
                .commit_id())
        };
        rift_history::fixture::commit_all(&linked, "one function");
        let few = head()?;
        std::fs::write(
            linked.join("lib.rs"),
            "pub fn cedar() {}\npub fn birch() {}\npub fn maple() {}\npub fn rowan() {}\n",
        )?;
        rift_history::fixture::commit_all(&linked, "four functions");
        let many = head()?;
        rift_history::fixture::git(&linked, &["checkout", "-q", "--detach", &few]);

        let server = repository_server(&main).await?;
        let answer = repository_symbol(&server, &linked, "cedar").await?;
        assert_repository_symbol(&answer, "cedar")?;
        let mut stored = Vec::new();
        for commit in [&few, &many] {
            if commit == &many {
                rift_history::fixture::git(&linked, &["checkout", "-q", "--detach", &many]);
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let state = worktree_states(&main)?
                    .into_iter()
                    .find(|entry| entry.root == linked)
                    .ok_or("the worktree is listed")?
                    .state;
                if let WorktreeState::Indexed { head, symbols, .. } = &state
                    && head == commit
                {
                    stored.push(*symbols);
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the worktree is not stored as indexed at {commit}: {state:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("a repository server")?;
        let cell = Arc::clone(
            registry
                .workspaces
                .lock()
                .await
                .get(&linked)
                .ok_or("the linked worktree is served")?,
        );
        let (_, counts) = cell.get().ok_or("built")?.server.indexed().await;
        assert_eq!(stored[1], counts.symbols);
        assert!(stored[1] > stored[0], "{stored:?}");
        stop_server(server).await
    }

    /// A read naming a worktree whose background build waits raises that build to asked
    /// priority, and answers within the readiness timeout once the hold drops.
    #[tokio::test]
    async fn read_raises_priority() -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let (held, gate) = start_held_background_build(registry, &linked).await?;
        {
            let mut asked = std::pin::pin!(repository_symbol(&server, &linked, "cedar"));
            let raised = async {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                while gate.priorities(&linked)
                    != [crate::collection_gate::CollectionPriority::Asked]
                {
                    if tokio::time::Instant::now() >= deadline {
                        return Err("the read must raise the waiting build to asked priority");
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(())
            };
            tokio::select! {
                found = &mut asked => {
                    return Err(format!("the held worktree answered at once: {:?}", found.map(|_| ())).into());
                }
                raised = raised => raised?,
            }
            drop(held);
            let started = tokio::time::Instant::now();
            let answer = tokio::time::timeout(readiness(&main), &mut asked).await??;
            assert_eq!(answer.entry["name"], "cedar", "{:?}", answer.entry);
            rift_tracing::info!(elapsed = ?started.elapsed(), "the asked worktree answered");
        }
        stop_server(server).await
    }

    /// The answer of one `sources` call for `lib.rs` in the worktree at `root`.
    async fn repository_sources(
        server: &HttpServer,
        root: &Path,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&std::fs::canonicalize(root)?.to_string_lossy())?,
        );
        let service = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
        let address = "rift://source?namespace=local&path=lib.rs";
        let response = service
            .call_tool(
                CallToolRequestParams::new("sources").with_arguments(
                    serde_json::json!({"source": address, "context": worktree_context(root)?})
                        .as_object()
                        .cloned()
                        .ok_or("tool arguments must be an object")?,
                ),
            )
            .await?;
        service.cancel().await?;
        Ok(response
            .structured_content
            .ok_or("structured content must be served")?)
    }

    /// `sources` answers from the file while the background build of its worktree waits, and
    /// raises that build to asked priority as any read does.
    #[tokio::test]
    async fn sources_raise_the_build_of_their_worktree_without_waiting_for_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let (held, gate) = start_held_background_build(registry, &linked).await?;
        let answer = repository_sources(&server, &linked).await?;
        assert_eq!(
            answer["sources"][0]["text"], "pub fn cedar() {}",
            "{answer}"
        );
        assert_eq!(
            gate.priorities(&linked),
            [crate::collection_gate::CollectionPriority::Asked],
            "the build still waits, now before those nobody asked for"
        );
        drop(held);
        stop_server(server).await
    }

    /// `sources` in a worktree that is not indexed has it indexed, with background indexing
    /// off and no other read.
    #[tokio::test]
    async fn sources_have_their_worktree_indexed() -> Result<(), Box<dyn std::error::Error>> {
        use crate::index_management::{WorktreeState, worktree_states};
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let answer = repository_sources(&server, &linked).await?;
        assert_eq!(
            answer["sources"][0]["text"], "pub fn cedar() {}",
            "{answer}"
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let stored = worktree_states(&main)?
                .into_iter()
                .find(|entry| entry.root == linked)
                .map(|entry| entry.state);
            if matches!(stored, Some(WorktreeState::Indexed { .. })) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the worktree `sources` read is not indexed: {stored:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop_server(server).await
    }

    /// A Git control file that moves while a linked worktree prepares its index asks for a
    /// whole capture. The capture stands on the index the preparation published: no file
    /// the main worktree holds is read or parsed a second time.
    #[tokio::test]
    async fn a_whole_capture_asked_during_the_preparation_keeps_the_files_taken_from_the_peer()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_edited_linked_worktree()?;
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let held = crate::collection_gate::test_hold::hold(&linked);
        let observe = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let admitted = loop {
                let cell = registry.workspaces.lock().await.get(&linked).cloned();
                if let Some(cell) = cell.filter(|cell| cell.get().is_some()) {
                    break cell;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err("the linked worktree must be admitted while it is held");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let observed = admitted
                .get()
                .ok_or("the admitted worktree is built")?
                .supervisor
                .validation
                .observe_whole_workspace();
            drop(held);
            observed
                .map(|_| ())
                .map_err(|_| "the whole capture must be observed")
        };
        let (found, observed) = tokio::join!(repository_symbol(&server, &linked, "cedar"), observe);
        observed?;
        let _ = found?;
        assert_linked_read_only_the_changed_file(&server, &main, &linked).await?;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Each path at or below `root` that Windows refuses to open for deletion, with the
    /// code of the refusal. A handle opened without `FILE_SHARE_DELETE` refuses a request
    /// for `DELETE` access with a sharing violation, whatever else the request shares.
    #[cfg(windows)]
    fn held_against_deletion(
        root: &Path,
    ) -> std::io::Result<Vec<(std::path::PathBuf, Option<i32>)>> {
        use std::os::windows::fs::OpenOptionsExt as _;

        const DELETE: u32 = 0x0001_0000;
        const SHARE_READ_WRITE_DELETE: u32 = 0x7;
        // Opens a directory as a handle.
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_NOT_FOUND: i32 = 2;
        const PATH_NOT_FOUND: i32 = 3;

        let mut held = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(path) = pending.pop() {
            let opened = std::fs::OpenOptions::new()
                .access_mode(DELETE)
                .share_mode(SHARE_READ_WRITE_DELETE)
                .custom_flags(BACKUP_SEMANTICS)
                .open(&path);
            match opened.map_err(|error| error.raw_os_error()) {
                // A journal file SQLite removed between the listing and the open.
                Ok(_) | Err(Some(FILE_NOT_FOUND | PATH_NOT_FOUND)) => {}
                Err(code) => held.push((path.clone(), code)),
            }
            if path.is_dir() {
                for entry in std::fs::read_dir(&path)? {
                    pending.push(entry?.path());
                }
            }
        }
        held.sort();
        Ok(held)
    }

    /// A committed main worktree of settled files under the default workspace limit, and
    /// `count` linked worktrees of it that each change `lib.rs` alone.
    fn main_and_many_linked_worktrees(
        main_parent: &Path,
        linked_parent: &Path,
        count: usize,
    ) -> Result<(std::path::PathBuf, Vec<std::path::PathBuf>), Box<dyn std::error::Error>> {
        const EXTRA: usize = 24;
        let padding = format!("// {}\n", "padding ".repeat(24));
        let main = std::fs::canonicalize(main_parent)?;
        crate::server::hermetic_workspace(&main, "")?;
        std::fs::write(
            main.join("Cargo.toml"),
            "[package]\nname='workspace_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(
            main.join("lib.rs"),
            format!("pub fn amber() {{}}\n{padding}"),
        )?;
        let mut files = vec![
            "Cargo.toml".to_owned(),
            "lib.rs".to_owned(),
            "rift.toml".to_owned(),
        ];
        for number in 0..EXTRA {
            let name = format!("extra{number}.rs");
            std::fs::write(
                main.join(&name),
                format!("pub fn extra{number}() {{}}\n{padding}"),
            )?;
            files.push(name);
        }
        let files = files.iter().map(String::as_str).collect::<Vec<_>>();
        rift_history::fixture::init(&main);
        settle(&main, &files)?;
        rift_history::fixture::commit_all(&main, "add the shared files");
        let mut linked = Vec::new();
        for number in 0..count {
            let root = linked_parent.join(format!("worktree{number}"));
            rift_history::fixture::git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    root.to_str().ok_or("temporary path is UTF-8")?,
                    "HEAD",
                ],
            );
            settle(&root, &files)?;
            rift_history::fixture::git(&root, &["update-index", "--refresh"]);
            std::fs::write(
                root.join("lib.rs"),
                format!("pub fn worktree{number}() {{}}\n{padding}"),
            )?;
            linked.push(std::fs::canonicalize(root)?);
        }
        Ok((main, linked))
    }

    /// Holds each of `held` as a worktree with a read in progress, which never leaves for
    /// another, and reads each of `overflow` meanwhile: every such read is refused.
    async fn refuse_overflow_while_reading(
        server: &HttpServer,
        registry: &super::RepositoryWorkspaceRegistry,
        held: &[std::path::PathBuf],
        overflow: &[std::path::PathBuf],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut cells = Vec::new();
        for root in held {
            cells.push(
                registry
                    .workspaces
                    .lock()
                    .await
                    .get(root)
                    .cloned()
                    .ok_or("every held worktree is served")?,
            );
        }
        let mut reading = Vec::new();
        for cell in &cells {
            let workspace = cell.get().ok_or("every held worktree is built")?;
            reading.push(workspace.activity.begin());
        }
        let refused = futures_util::future::join_all(
            overflow
                .iter()
                .map(|root| repository_symbol(server, root, "amber")),
        )
        .await;
        for (root, found) in overflow.iter().zip(&refused) {
            assert!(
                found.is_err(),
                "{} is refused: every held worktree has a read in progress",
                root.display()
            );
        }
        drop(reading);
        Ok(())
    }

    /// A linked worktree whose index builds in the background, found within thirty seconds.
    async fn building_linked_worktree(
        registry: &super::RepositoryWorkspaceRegistry,
        main: &Path,
    ) -> Result<std::path::PathBuf, String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let cells = registry
                .workspaces
                .lock()
                .await
                .iter()
                .map(|(root, cell)| (root.clone(), Arc::clone(cell)))
                .collect::<Vec<_>>();
            for (root, cell) in cells {
                if root != main
                    && let Some(workspace) = cell.get()
                    && workspace.server.preparation_runs().await
                {
                    return Ok(root);
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("no linked worktree was observed building".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Every held linked worktree lays its index over main's one base generation, the held
    /// workspaces share one index pool, and the held worktrees own together no more than
    /// twice what main owns.
    async fn assert_held_worktrees_share_main_base(
        registry: &super::RepositoryWorkspaceRegistry,
        main: &Path,
        held: &[std::path::PathBuf],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut pools = std::collections::BTreeSet::new();
        let mut indexes = Vec::new();
        for root in std::iter::once(main).chain(held.iter().map(std::path::PathBuf::as_path)) {
            let cell = registry
                .workspaces
                .lock()
                .await
                .get(root)
                .cloned()
                .ok_or("every held worktree is served")?;
            let workspace = cell.get().ok_or("every held worktree is built")?;
            pools.insert(Arc::as_ptr(&workspace.database.readings()));
            indexes.push(workspace.server.published_index().await);
        }
        assert_eq!(pools.len(), 1, "every held worktree reports one index pool");
        let (main_index, overlays) = indexes.split_first().ok_or("main is held")?;
        assert!(main_index.base().is_none(), "main builds whole");
        let mut owned = 0;
        let mut generations = std::collections::BTreeSet::new();
        for (number, index) in overlays.iter().enumerate() {
            let base = index
                .base()
                .ok_or_else(|| format!("held worktree {number} is an overlay"))?;
            assert!(
                Arc::ptr_eq(base.index(), main_index),
                "held worktree {number} lays over main's index"
            );
            generations.insert(base.generation());
            owned += index.owned_bytes();
        }
        assert_eq!(generations.len(), 1, "one base generation: {generations:?}");
        assert!(
            owned <= 2 * main_index.owned_bytes(),
            "fifteen worktrees own {owned} bytes, main owns {}",
            main_index.owned_bytes()
        );
        Ok(())
    }

    /// A read of one worktree with the requests it made.
    #[derive(Debug)]
    struct MeasuredRead {
        root: std::path::PathBuf,
        steps: Vec<Step>,
        found: Result<(), String>,
    }

    async fn measured_read(
        server: &HttpServer,
        root: &Path,
        name: &str,
        context: &str,
    ) -> MeasuredRead {
        let mut steps = Vec::new();
        let found = Box::pin(repository_symbol_in_steps(
            server, root, name, context, &mut steps,
        ))
        .await;
        let found = match found {
            Ok(read) => read.refusal.map_or(Ok(()), Err),
            Err(error) => Err(error.to_string()),
        };
        MeasuredRead {
            root: root.to_path_buf(),
            steps,
            found,
        }
    }

    /// Every read is answered, and each of its requests by itself within `readiness`. The
    /// failure names the requests of all reads: they run at once and slow each other.
    fn assert_each_request_within(readiness: Duration, reads: &[MeasuredRead]) {
        let missed = reads
            .iter()
            .filter(|read| {
                read.found.is_err() || read.steps.iter().any(|(_, took)| *took >= readiness)
            })
            .map(|read| read.root.display().to_string())
            .collect::<Vec<_>>();
        let measured = reads
            .iter()
            .map(|read| format!("{read:?}"))
            .collect::<Vec<_>>();
        assert!(
            missed.is_empty(),
            "failed, or a request took as long as server.timeouts.index, {readiness:?}: {missed:?}\n{}",
            measured.join("\n")
        );
    }

    /// Nineteen worktrees of one repository, main and eighteen linked ones, served under the
    /// default limit of sixteen held workspaces. Reads of fifteen linked worktrees start at
    /// once and are admitted beside main; a worktree with a read in progress never leaves,
    /// so while the fifteen are held as reading, the reads of the other three are refused.
    /// A worktree is observed building in the background, and it and main are read meanwhile.
    /// Each request of these seventeen reads is measured by itself against
    /// `server.timeouts.index`: the connect, which opens the worktree, every `search`,
    /// and `symbols`. Every held linked worktree then lays its index over main's one base
    /// generation, the held workspaces share one index pool, and the held worktrees own
    /// together no more than twice what main owns.
    #[tokio::test]
    async fn nineteen_worktrees_share_one_base() -> Result<(), Box<dyn std::error::Error>> {
        const HELD_LINKED: usize = 15;
        const LINKED: usize = 18;
        let directory = tempfile::tempdir()?;
        let parent = tempfile::tempdir()?;
        let (main, linked) =
            main_and_many_linked_worktrees(directory.path(), parent.path(), LINKED)?;
        let server = repository_server(&main).await?;
        assert_eq!(
            server.server_configuration().workspaces,
            rift_protocol::configuration::SERVER_WORKSPACES_DEFAULT,
            "the default limit is in force"
        );
        let readiness =
            Duration::from_millis(server.server_configuration().timeouts.index.milliseconds());
        let _ = repository_symbol(&server, &main, "amber").await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        // Git blocks the thread all reads share, so it is asked before the first one starts.
        let main_context = worktree_context(&main)?;
        let targets = linked
            .iter()
            .enumerate()
            .map(|(number, root)| Ok((root, format!("worktree{number}"), worktree_context(root)?)))
            .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
        let starts = futures_util::future::join_all(
            targets
                .iter()
                .take(HELD_LINKED)
                .map(|(root, name, context)| measured_read(&server, root, name, context)),
        );
        // A worktree whose index builds in the background, found while the starts run.
        let during_builds = async {
            let building = building_linked_worktree(registry, &main).await?;
            let (root, name, context) = targets
                .iter()
                .find(|(root, _, _)| **root == building)
                .ok_or("the building worktree is a linked one")?;
            let reads = Box::pin(futures_util::future::join(
                measured_read(&server, root, name, context),
                measured_read(&server, &main, "amber", &main_context),
            ))
            .await;
            Ok::<_, String>(reads)
        };
        let (starts, during_builds) = tokio::join!(starts, during_builds);
        let (building_read, main_read) = during_builds?;
        let held = starts
            .iter()
            .map(|read| read.root.clone())
            .collect::<Vec<_>>();
        let mut reads = vec![building_read, main_read];
        reads.extend(starts);
        assert_each_request_within(readiness, &reads);
        assert_eq!(held.len(), HELD_LINKED, "fifteen linked worktrees are held");
        refuse_overflow_while_reading(&server, registry, &held, &linked[HELD_LINKED..]).await?;
        assert_eq!(
            registry.workspaces.lock().await.len(),
            HELD_LINKED + 1,
            "main and fifteen linked worktrees are held: sixteen workspaces"
        );
        assert_held_worktrees_share_main_base(registry, &main, &held).await?;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Reads take their own slots (D22): with every build slot of the shared executor held,
    /// as when background indexing occupies them, a read of main and a read of an indexed
    /// linked worktree each answer within `server.timeouts.index`.
    #[tokio::test]
    async fn reads_answer_while_every_build_slot_is_held() -> Result<(), Box<dyn std::error::Error>>
    {
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let readiness =
            Duration::from_millis(server.server_configuration().timeouts.index.milliseconds());
        let _ = repository_symbol(&server, &main, "amber").await?;
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let slots = u32::try_from(server.server_configuration().limits.cpu)?;
        let builds = registry
            .lanes
            .collection
            .operations
            .acquire_many(slots)
            .await?;
        for (root, name) in [(&main, "amber"), (&linked, "cedar")] {
            let started = tokio::time::Instant::now();
            let _ = repository_symbol(&server, root, name).await?;
            assert!(
                started.elapsed() < readiness,
                "{} answered in {:?} with every build slot held",
                root.display(),
                started.elapsed()
            );
        }
        drop(builds);
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Main and two linked worktrees share one pool reading. Stopping main releases its
    /// election while both linked worktrees keep using the pool; the last stop closes it.
    #[tokio::test]
    async fn main_and_two_worktrees_share_one_pool_until_the_last_workspace_stops()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let second_parent = tempfile::tempdir()?;
        let second = add_linked_worktree(&main, second_parent.path())?;
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        let _ = repository_symbol(&server, &second, "amber").await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("the repository registry is retained")?;
        let mut cells = Vec::new();
        for root in [&main, &linked, &second] {
            let cell = registry
                .workspaces
                .lock()
                .await
                .get(root)
                .cloned()
                .ok_or("the workspace is served")?;
            cells.push(cell);
        }
        let mut pools = std::collections::BTreeSet::new();
        let mut metrics = std::collections::BTreeSet::new();
        for cell in &cells {
            let workspace = cell.get().ok_or("the workspace is built")?;
            pools.insert(Arc::as_ptr(&workspace.database.readings()));
            metrics.insert(Arc::as_ptr(&workspace.logs.readings()));
        }
        assert_eq!(pools.len(), 1, "three workspaces report one index pool");
        assert_eq!(metrics.len(), 3, "each workspace keeps its metrics store");
        let database = Arc::clone(&cells[0].get().ok_or("main is built")?.database);

        for (position, root) in [&main, &linked, &second].into_iter().enumerate() {
            // A release pass may already hold this cell. Serialize the manual
            // stop with that pass so only one of them closes the metrics writer.
            let pass = registry.release_gate.lock().await;
            assert!(registry.workspaces.lock().await.remove(root).is_some());
            let workspace = cells[position].get().ok_or("the workspace is built")?;
            super::stop_repository_workspace(
                &registry.databases,
                root,
                workspace,
                tokio::time::Instant::now() + STEP_MAX,
            )
            .await?;
            drop(pass);
            let _lease = crate::claim(root).expect("the stopped workspace releases its election");
            if position < 2 {
                drop(database.hold_connection().await?);
                let _ = repository_symbol(&server, &second, "amber").await?;
            }
        }
        assert!(
            database.compact_index(&|_| {}).await.is_err(),
            "the last workspace closes the shared pool"
        );
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(STEP_MAX).await;
        stopped?;
        Ok(())
    }

    /// A worktree whose folder is removed stops being served on the next release pass,
    /// active or not, and the process keeps serving the main worktree.
    #[tokio::test]
    async fn a_removed_worktree_is_released_and_the_others_stay_served()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_main_directory, linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        let registry = Arc::clone(
            server
                .repository_workspaces
                .as_ref()
                .ok_or("repository server must retain its workspace registry")?,
        );

        #[cfg(windows)]
        assert_eq!(
            held_against_deletion(&linked)?,
            Vec::new(),
            "a served worktree shares deletion of every file"
        );
        // Named as it was added: Git refuses the verbatim path Windows canonicalizes to.
        let added = linked_parent.path().join("linked");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "remove",
                "--force",
                added.to_str().ok_or("temporary path is UTF-8")?,
            ],
        );
        registry.evict_released().await;

        assert_eq!(
            retained_workspaces(&registry).await.0,
            vec![main.clone()],
            "the removed worktree left the registry"
        );
        let _ = repository_symbol(&server, &main, "amber").await?;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Replacing a retained worktree cannot serve the old index or its configuration
    /// refusal. The first request gets the same-request refusal until release (#2036).
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_recreated_worktree_refuses_the_old_service_until_release()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, parent, main, linked) = main_and_linked_worktree()?;
        let mut registry = unserved_registry_of(&main, 2)?;
        registry.common_directory = rift_history::Repository::open(&main)?
            .common_directory()
            .to_path_buf();
        let registry = Arc::new(registry);
        let workspace = registry
            .build_workspace(linked.clone())
            .await
            .map_err(|error| format!("build: {error:?}"))?;
        let cell = Arc::new(tokio::sync::OnceCell::new());
        cell.set(workspace)
            .map_err(|_| "workspace cell must be empty")?;
        registry
            .workspaces
            .lock()
            .await
            .insert(linked.clone(), Arc::clone(&cell));
        // Keep the old directory alive to make replacement deterministic without a pause.
        std::fs::rename(&linked, parent.path().join("parked"))?;
        rift_history::fixture::git(&main, &["worktree", "remove", "--force", "linked"]);
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().ok_or("worktree path")?,
                "HEAD",
            ],
        );
        std::fs::write(linked.join("lib.rs"), "pub fn recreated() {}\n")?;
        let refused = registry.active_workspace(&linked, &cell, |_| ()).await;
        assert!(matches!(refused, Err(refusal) if refusal == super::WORKSPACE_CHANGING));
        assert!(cell.get().ok_or("retained workspace")?.stop.is_cancelled());
        let response = registry.refusal_response(super::WORKSPACE_CHANGING).await;
        assert_eq!(
            crate::http::WorkspaceRefusal::named_by(response.headers()),
            Some(crate::http::WorkspaceRefusal::Changing)
        );
        let entry = crate::index_management::worktree_states(&main)?
            .into_iter()
            .find(|entry| entry.root == linked)
            .ok_or("replacement worktree")?;
        let state = crate::index_management::WorktreeState::Queued;
        crate::index_management::set_worktree_state(
            &main,
            (entry.name.as_deref(), entry.created),
            state.clone(),
        )?;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_mcp::repository_http=info")
            .install()?;
        registry.evict_released().await;
        drop(recorder);
        assert!(drain.queued_records().iter().any(|record| {
            record.message() == "workspace released" && record.fields().contains("replaced")
        }));
        let stored = crate::index_management::worktree_states(&main)?
            .into_iter()
            .find(|entry| entry.root == linked)
            .ok_or("replacement worktree")?;
        assert_eq!(stored.state, state);
        assert!(!registry.workspaces.lock().await.contains_key(&linked));
        let (server, active) = registry
            .workspace_for(&linked, |workspace| workspace.server.clone())
            .await
            .map_err(|error| format!("reopen: {error:?}"))?;
        drop(active);
        assert_eq!(
            workspace_source(server, &worktree_context(&linked)?).await?,
            "pub fn recreated() {}"
        );
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// Reads the complete local source through one admitted workspace's MCP service.
    async fn workspace_source(
        server: crate::RiftMcp,
        context: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .map_err(|error| error.to_string())?;
            service.waiting().await.map_err(|error| error.to_string())?;
            Ok::<_, String>(())
        });
        let client = ().serve(client_transport).await?;
        let arguments = serde_json::json!({
            "source": "rift://source?namespace=local&path=lib.rs", "context": context,
        });
        let request = CallToolRequestParams::new("sources")
            .with_arguments(serde_json::from_value(arguments)?);
        let result = client.call_tool(request).await?;
        let source = result
            .structured_content
            .as_ref()
            .and_then(|answer| answer["sources"][0]["text"].as_str())
            .ok_or("the new workspace answers its source")?
            .to_owned();
        client.cancel().await?;
        serving.await??;
        Ok(source)
    }

    /// Publishing the index and saving syntax can occupy all blocking threads.
    /// A request for an open workspace must still reach the tool's timer.
    #[test]
    fn an_open_workspace_answers_while_every_blocking_thread_is_held()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()?;
        runtime.block_on(async {
            let directory = tempfile::tempdir()?;
            let root = committed_workspace(directory.path())?;
            let registry = Arc::new(unserved_registry(&root)?);
            let workspace = registry
                .build_workspace(root.clone())
                .await
                .map_err(|error| format!("build: {error:?}"))?;
            let cell = Arc::new(tokio::sync::OnceCell::new());
            cell.set(workspace)
                .map_err(|_| "workspace cell must be empty")?;
            registry.workspaces.lock().await.insert(root.clone(), cell);

            let (occupied, ready) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let blocking = tokio::task::spawn_blocking(move || {
                let _ = occupied.send(());
                let _ = released.recv();
            });
            ready.await?;
            let answer =
                tokio::time::timeout(STEP_MAX, registry.workspace_for(&root, |_| ())).await;
            drop(release);
            blocking.await?;
            drop(answer?.map_err(|error| format!("admission: {error:?}"))?);
            registry
                .shutdown(tokio::time::Instant::now() + STEP_MAX)
                .await?;
            Ok(())
        })
    }

    #[tokio::test]
    async fn a_stalled_identity_check_is_shared_and_leaves_other_workspaces_free()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = super::WorkspaceIdentity::pool()?;
        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let slow = Arc::new(super::WorkspaceIdentity::open(first.path())?);
        let other = Arc::new(super::WorkspaceIdentity::open(second.path())?);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        // Drop the first caller as soon as the worker starts the check.
        tokio::select! {
            result = slow.check_shared(&pool, move |_| {
                let _ = started.send(());
                let _ = held.recv();
                false
            }) => panic!("the check must still be running: {result:?}"),
            ready = tokio::time::timeout(STEP_MAX, ready) => ready??,
        }

        let mut joined = std::pin::pin!(slow.check_shared(&pool, |_| true));
        let root = second.path().to_path_buf();
        tokio::select! {
            biased;
            result = &mut joined => panic!("a second check ran: {result:?}"),
            answer = tokio::time::timeout(STEP_MAX, other.check_shared(&pool, move |identity| identity.matches(&root))) => {
                assert!(answer.map_err(|_| "one stalled root blocked another workspace")??);
            }
        }
        drop(release);
        assert!(!tokio::time::timeout(STEP_MAX, joined).await??);
        assert!(slow.check_shared(&pool, |_| true).await?);
        Ok(())
    }

    #[tokio::test]
    async fn a_queued_identity_check_with_no_callers_skips_the_disk()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build()?;
        let directory = tempfile::tempdir()?;
        let identity = Arc::new(super::WorkspaceIdentity::open(directory.path())?);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (started, ready) = tokio::sync::oneshot::channel();
        pool.spawn(move || {
            let _ = started.send(());
            let _ = held.recv();
        });
        tokio::time::timeout(STEP_MAX, ready).await??;
        let (read, opened) = tokio::sync::oneshot::channel();
        tokio::select! {
            biased;
            result = identity.check_shared(&pool, move |_| read.send(()).is_ok()) => panic!("worker is busy: {result:?}"),
            () = std::future::ready(()) => {}
        }
        drop(release);
        assert!(tokio::time::timeout(STEP_MAX, opened).await?.is_err());
        assert!(identity.check_shared(&pool, |_| true).await?);
        Ok(())
    }

    /// A disconnected client can leave work running until its next cancellation
    /// check. A new connection can list tools while every worker is still busy.
    #[tokio::test]
    async fn a_new_connection_lists_tools_while_cancelled_reads_finish()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let server = repository_server(&root).await?;
        let registry = server.repository_workspaces.as_ref().ok_or("registry")?;
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .build()?;
        assert_repository_tools_list(&http, &server, &root).await?;

        let mut releases = Vec::new();
        for _ in 0..registry.lanes.read.rayon_pool.current_num_threads() {
            let lane = registry.lanes.read.clone();
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            let caller = tokio::spawn(async move {
                lane.run_while_awaited("held read", move |_| {
                    let _ = started.send(());
                    let _ = held.recv();
                    Ok(())
                })
                .await
            });
            tokio::time::timeout(STEP_MAX, ready).await??;
            caller.abort();
            assert!(caller.await.is_err_and(|error| error.is_cancelled()));
        }
        assert_repository_tools_list(&http, &server, &root).await?;
        drop(releases);
        stop_server(server).await
    }

    /// The wait to find a retained workspace is part of the index deadline.
    #[tokio::test(start_paused = true)]
    async fn repository_routing_spends_the_index_deadline() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let registry = Arc::new(unserved_registry(directory.path())?);
        let _held = registry.workspaces.lock().await;
        let mut request = super::Request::new(super::Body::empty());
        let index = registry.settings.readiness_timeout();
        let admission = registry.requested_workspace(&mut request, |_| ());
        let refused = tokio::time::timeout(index + STEP_MAX, admission)
            .await?
            .err()
            .ok_or("the held registry cannot admit a request")?;
        assert_eq!(
            refused,
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "repository admission timed out"
            )
        );

        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let response = registry.refusal_response(refused).await;
        drop(recorder);
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let records = drain.queued_records();
        let mut refusals = records
            .iter()
            .filter(|record| record.message() == "repository request refused");
        let record = refusals.next().ok_or("missing admission refusal")?;
        assert!(refusals.next().is_none());
        assert_eq!(record.level(), "warn");
        let fields: serde_json::Value = serde_json::from_str(record.fields())?;
        assert_eq!(fields["status"], "503");
        assert_eq!(fields["refusal"], "repository admission timed out");
        Ok(())
    }

    /// Identity checks of an open workspace do not need a read place. The held permit
    /// is released only after the request answers (#2036).
    #[tokio::test]
    async fn an_open_workspace_answers_while_every_read_place_is_held()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let registry = Arc::new(unserved_registry(&root)?);
        let workspace = registry
            .build_workspace(root.clone())
            .await
            .map_err(|error| format!("build: {error:?}"))?;
        let cell = Arc::new(tokio::sync::OnceCell::new());
        cell.set(workspace)
            .map_err(|_| "workspace cell must be empty")?;
        registry.workspaces.lock().await.insert(root.clone(), cell);
        let permits = registry.lanes.read.rayon_pool.current_num_threads();
        let holder = Arc::clone(&registry.lanes.read.operations)
            .acquire_many_owned(u32::try_from(permits)?)
            .await?;
        // A paused clock can jump to the admission deadline while Rayon checks the root.
        assert_eq!(registry.lanes.read.operations.available_permits(), 0);
        let ((), activity) = registry
            .workspace_for(&root, |_| ())
            .await
            .map_err(|error| format!("an open workspace needs no read place: {error:?}"))?;
        drop(activity);
        drop(holder);
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// An oldest-worktree stop retains the 503 transport refusal that the proxy resends,
    /// instead of reporting that an unchanged folder was replaced (#2036).
    #[tokio::test]
    async fn an_oldest_workspace_keeps_the_stopping_refusal()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let registry = unserved_registry(&root)?;
        let workspace = registry
            .build_workspace(root.clone())
            .await
            .map_err(|error| format!("build: {error:?}"))?;
        let cell = Arc::new(tokio::sync::OnceCell::new());
        cell.set(workspace)
            .map_err(|_| "workspace cell must be empty")?;
        registry
            .workspaces
            .lock()
            .await
            .insert(root.clone(), Arc::clone(&cell));
        cell.get().ok_or("retained workspace")?.stop.cancel();
        let refusal = registry
            .active_workspace(&root, &cell, |_| ())
            .await
            .err()
            .ok_or("a stopping workspace refuses new requests")?;
        assert_eq!(refusal, super::RepositoryWorkspaceRegistry::stopping());
        let response = registry.refusal_response(refusal).await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(crate::http::WorkspaceRefusal::named_by(response.headers()).is_none());
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// A sync requested before removal takes its lock only after leaving the queue.
    #[tokio::test]
    async fn removal_with_git_unlinked_keeps_a_queued_sync_in_its_original_store()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        let registry = unserved_registry_of(&main, 2)?;
        let workspace = registry
            .build_workspace(linked.clone())
            .await
            .map_err(|e| format!("{e:?}"))?;
        let ticket = workspace.server.sync_ticket();
        let state = linked.join(".rift");
        std::fs::remove_file(linked.join(".git"))?;
        if state.is_dir() {
            std::fs::remove_dir_all(&state)?;
        }
        let lock = workspace.logs.path().with_file_name("index-sync.lock");
        tokio::select! {
            result = workspace.server.sync_served((crate::index_management::SyncMode::Initial, None), &ticket, &|_| {}) => { result?; }
            () = async {
                while !lock.is_file() {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        assert!(lock.is_file());
        for entry in std::fs::read_dir(&linked)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                std::fs::remove_file(entry.path())?;
            }
        }
        std::fs::remove_dir(&linked)
            .expect("Git must be able to remove the listed checkout after sync admission");
        super::stop_repository_workspace(
            &registry.databases,
            &linked,
            &workspace,
            tokio::time::Instant::now() + STEP_MAX,
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn removal_round_three_startup_collects_only_closed_unregistered_stores()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, parent, main, linked) = main_and_linked_worktree()?;
        let state = |path: &Path| -> Result<_, Box<dyn std::error::Error>> {
            let claim = crate::claim(path)?;
            Ok(claim.state_directory.clone())
        };
        let project = |name: &str| -> std::io::Result<_> {
            let path = linked.join(name);
            std::fs::create_dir(&path)?;
            Ok(path)
        };
        let closed = state(&linked)?;
        let held = crate::claim(&project("busy")?)?;
        let busy = held.state_directory.clone();
        let other = state(&project("other")?)?;
        std::fs::write(other.join("notes"), "keep")?;
        #[cfg(unix)]
        let symlink = {
            let path = state(&project("links")?)?.join("metrics");
            std::os::unix::fs::symlink(other.join("notes"), &path)?;
            path
        };
        let logs = project("logs")?;
        let storage = crate::WorkspaceStorage::open(&logs).await?;
        let reader = crate::WorkspaceStorage::open_logs(&logs).ok_or("linked logs")?;
        let metrics = reader.path().to_owned();
        crate::http::close_logs(
            Some(&*storage.logs()),
            tokio::time::Instant::now() + STEP_MAX,
        )
        .await?;
        drop(storage);
        rift_history::fixture::git(&main, &["worktree", "remove", "--force", "linked"]);
        let replacement = add_linked_worktree(&main, parent.path())?;
        let live = state(&replacement)?;
        assert_ne!(live, closed);
        let server = repository_server(&main).await?;
        assert!(live.join("server.lock").is_file());
        assert!(busy.join("server.lock").is_file());
        assert!(metrics.is_file());
        assert_eq!(std::fs::read(other.join("notes"))?, b"keep");
        #[cfg(unix)]
        assert!(symlink.is_symlink());
        assert!(
            !closed.exists(),
            "startup left a closed orphan at {closed:?}"
        );
        stop_server(server).await?;
        drop(held);
        drop(reader);
        let server = repository_server(&main).await?;
        assert!(!busy.exists());
        assert!(!metrics.exists());
        stop_server(server).await
    }

    #[tokio::test]
    async fn removal_round_three_release_collects_a_removed_worktrees_store()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        let mut registry = unserved_registry_of(&main, 2)?;
        registry.common_directory = main.join(".git");
        let store = crate::claim(&linked)?.state_directory.clone();
        registry.workspaces.lock().await.stored.insert(linked, None);
        rift_history::fixture::git(&main, &["worktree", "remove", "--force", "linked"]);
        registry.evict_released().await;
        assert!(!store.exists(), "release left a closed orphan at {store:?}");
        Ok(())
    }

    #[tokio::test]
    async fn removal_round_two_a_first_read_cannot_admit_the_enclosing_checkout()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path())?;
        let linked = add_linked_worktree(&main, directory.path())?;
        let mut registry = unserved_registry_of(&main, 2)?;
        registry.common_directory = std::fs::canonicalize(main.join(".git"))?;
        std::fs::remove_file(linked.join(".git"))?;
        let admission = registry.admitted_cell(&linked, asked()).await;
        assert!(
            matches!(admission, Err(reason) if reason == super::WORKSPACE_OUTSIDE),
            "a read must refuse the missing linked checkout before claiming its parent's storage"
        );
        Ok(())
    }

    #[tokio::test]
    async fn removal_round_two_a_claim_cannot_open_a_replacement_repository()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, _main, linked) = main_and_linked_worktree()?;
        let (lease, _) = super::claim_workspace(&linked, super::WorkspaceIdentity::open(&linked)?)
            .map_err(|e| format!("{e:?}"))?;
        std::fs::remove_file(linked.join(".git"))?;
        rift_history::fixture::init(&linked);
        let opened = crate::WorkspaceStorage::open_shared(
            &linked,
            Arc::new(lease),
            &super::RepositoryDatabases::default(),
        )
        .await;
        assert!(
            opened.is_err(),
            "the old claim opened the replacement's index"
        );
        assert!(!linked.join(".git/.rift").exists());
        Ok(())
    }

    fn entries(root: &Path) -> std::io::Result<std::collections::BTreeSet<std::ffi::OsString>> {
        std::fs::read_dir(root)?
            .map(|entry| entry.map(|file| file.file_name()))
            .collect()
    }

    #[tokio::test]
    async fn removal_round_two_first_metrics_open_leaves_the_admin_listing_intact()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, parent, main, linked) = main_and_linked_worktree()?;
        let admin = rift_history::Repository::open(&linked)?
            .administrative_directory()
            .to_path_buf();
        let before = entries(&admin)?;
        let storage = crate::WorkspaceStorage::open(&linked).await?;
        let first = storage.logs().path().to_path_buf();
        assert!(first.is_file());
        assert_eq!(
            entries(&admin)?,
            before,
            "metrics refilled Git's private directory"
        );
        drop(storage);
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "remove",
                "--force",
                parent.path().join("linked").to_str().ok_or("linked path")?,
            ],
        );
        let replacement = add_linked_worktree(&main, parent.path())?;
        let reopened = crate::WorkspaceStorage::open(&replacement).await?;
        assert_ne!(first, reopened.logs().path());
        Ok(())
    }

    #[test]
    fn removal_round_two_opening_a_generation_leaves_the_admin_listing_intact()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, _main, linked) = main_and_linked_worktree()?;
        let admin = rift_history::Repository::open(&linked)?
            .administrative_directory()
            .to_path_buf();
        let before = entries(&admin)?;
        let cache = rift_index::WorkspaceContentCache::default().for_workspace(&linked)?;
        let _view = cache
            .repository_view(&rift_protocol::identity::SymbolNamespace::Local, "index")?
            .ok_or("linked generation")?;
        assert_eq!(
            entries(&admin)?,
            before,
            "the generation refilled Git's private directory"
        );
        Ok(())
    }

    #[tokio::test]
    async fn removal_round_two_serve_read_edit_sync_and_stop_leave_only_the_user_edit()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        let admin = rift_history::Repository::open(&linked)?
            .administrative_directory()
            .to_path_buf();
        let git_files = entries(&admin)?;
        let mut checkout = entries(&linked)?
            .into_iter()
            .map(|name| {
                let bytes = std::fs::read(linked.join(&name))?;
                Ok((name, bytes))
            })
            .collect::<std::io::Result<std::collections::BTreeMap<_, _>>>()?;
        let server = repository_server(&main).await?;
        let read = repository_symbol(&server, &linked, "cedar").await?;
        assert_eq!(read.entry["name"], "cedar");
        let edit = b"pub fn maple() {}\n";
        std::fs::write(linked.join("lib.rs"), edit)?;
        checkout.insert("lib.rs".into(), edit.to_vec());
        {
            let registry = server
                .repository_workspaces
                .as_ref()
                .ok_or("workspace registry")?;
            let cell = registry
                .workspaces
                .lock()
                .await
                .get(&linked)
                .cloned()
                .ok_or("linked cell")?;
            let workspace = cell.get().ok_or("linked workspace")?;
            let ticket = workspace.server.sync_ticket();
            workspace
                .server
                .sync_served(
                    (crate::index_management::SyncMode::Initial, Some(1)),
                    &ticket,
                    &|_| {},
                )
                .await?;
        }
        let read = repository_symbol(&server, &linked, "maple").await?;
        assert_eq!(read.entry["name"], "maple");
        stop_server(server).await?;
        assert_eq!(entries(&linked)?, checkout.keys().cloned().collect());
        for (file, bytes) in checkout {
            assert_eq!(std::fs::read(linked.join(file))?, bytes);
        }
        assert_eq!(entries(&admin)?, git_files);
        Ok(())
    }

    /// Background enumeration knows a checkout root, never a project of its parent.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn removal_before_the_workspace_admission_of_a_nested_background_build()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path())?;
        let linked = add_linked_worktree(&main, directory.path())?;
        let mut registry = unserved_registry_of(&main, 2)?;
        registry.common_directory = std::fs::canonicalize(main.join(".git"))?;
        let wanted = crate::worktree_indexing::wanted(&main, 2)?
            .into_iter()
            .find(|wanted| wanted.root() == linked)
            .ok_or("linked worktree scheduled")?;
        for entry in std::fs::read_dir(&linked)? {
            std::fs::remove_file(entry?.path())?;
        }
        registry
            .index_in_background(&wanted)
            .await
            .map_err(|e| format!("{e:?}"))?;
        std::fs::remove_dir(&linked)
            .expect("Git must be able to remove the listed checkout after background admission");
        Ok(())
    }

    /// Losing the .git file of a nested checkout exposes the enclosing repository.
    /// Hold the build gate until membership is settled and Git has emptied the folder.
    #[tokio::test]
    async fn removal_before_the_workspace_claim_inside_main_keeps_the_admitted_checkout()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path())?;
        let linked = add_linked_worktree(&main, directory.path())?;
        let mut registry = unserved_registry_of(&main, 2)?;
        registry.common_directory = std::fs::canonicalize(main.join(".git"))?;
        let registry = Arc::new(registry);
        let gate = registry.build_gate.lock().await;
        let deadline = tokio::time::Instant::now() + STEP_MAX;
        let mut opening =
            std::pin::pin!(Arc::clone(&registry).opened(linked.clone(), deadline, None));
        tokio::select! {
            _ = &mut opening => return Err("the build must wait at the gate".into()),
            () = async {
                while !registry.workspaces.lock().await.contains_key(&linked) {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        for entry in std::fs::read_dir(&linked)? {
            std::fs::remove_file(entry?.path())?;
        }
        drop(gate);
        let built = opening.await;
        std::fs::remove_dir(&linked).expect("Git must be able to remove the nested worktree");
        assert!(matches!(built, Err(refusal) if refusal == super::WORKSPACE_CHANGING));
        Ok(())
    }

    /// Git has listed the checkout and unlinked every entry, but has yet to remove
    /// the directory. Resume a workspace build admitted before the listing.
    #[tokio::test]
    async fn removal_before_the_workspace_claim_leaves_git_an_empty_folder()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        let mut registry = unserved_registry_of(&main, 2)?;
        registry.common_directory = std::fs::canonicalize(main.join(".git"))?;
        let (cell, identity) = registry
            .admitted_cell(&linked, asked())
            .await
            .map_err(|e| format!("{e:?}"))?;
        for entry in std::fs::read_dir(&linked)? {
            std::fs::remove_file(entry?.path())?;
        }
        let build = cell
            .get_or_try_init(|| registry.build_admitted(linked.clone(), identity))
            .await;
        std::fs::remove_dir(&linked)
            .expect("Git must be able to remove the listed checkout after the claim");
        assert!(matches!(build, Err(refusal) if refusal == super::WORKSPACE_CHANGING));
        Ok(())
    }

    /// The election finished before Git emptied the checkout. Only the storage open
    /// runs between the last unlink and the final rmdir.
    #[tokio::test]
    async fn removal_after_the_workspace_claim_cannot_open_an_unversioned_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, _main, linked) = main_and_linked_worktree()?;
        let (lease, _identity) =
            super::claim_workspace(&linked, super::WorkspaceIdentity::open(&linked)?)
                .map_err(|e| format!("{e:?}"))?;
        for entry in std::fs::read_dir(&linked)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
        }
        let opened = crate::WorkspaceStorage::open_shared(
            &linked,
            Arc::new(lease),
            &super::RepositoryDatabases::default(),
        )
        .await;
        std::fs::remove_dir(&linked)
            .expect("Git must be able to remove the listed checkout after storage opens");
        assert!(opened.is_err());
        Ok(())
    }

    /// Git can visit the state folder before the .git file. Even with that file
    /// still readable, opening a workspace must leave both listings valid.
    #[tokio::test]
    async fn removal_with_git_still_present_keeps_workspace_writes_outside_the_checkout()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        let state = linked.join(".rift");
        std::fs::create_dir(&state)?;
        let registry = unserved_registry_of(&main, 2)?;
        let workspace = registry
            .build_workspace(linked.clone())
            .await
            .map_err(|e| format!("{e:?}"))?;
        std::fs::remove_dir(&state).expect("Git must be able to remove the listed state folder");
        let store = workspace.logs.path().parent().ok_or("state folder")?;
        assert!(
            store.starts_with(main.join(".git/.rift/linked")),
            "{store:?}"
        );
        assert!(store.join("server.lock").is_file());
        assert!(store.join("tree-origin").is_file());
        assert_eq!(
            crate::WorkspaceStorage::open_logs(&linked)
                .ok_or("linked logs")?
                .path(),
            workspace.logs.path()
        );
        assert!(
            crate::claim(&linked).is_err(),
            "the workspace still owns its lease"
        );
        super::stop_repository_workspace(
            &registry.databases,
            &linked,
            &workspace,
            tokio::time::Instant::now() + STEP_MAX,
        )
        .await?;
        Ok(())
    }

    /// Emptying and adding a worktree again keeps the folder's identity but replaces its
    /// Git entry. That service must leave before the next request (#2036).
    #[cfg(not(windows))]
    #[tokio::test]
    async fn an_emptied_worktree_refuses_its_retained_service()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, parent, main, linked) = main_and_linked_worktree()?;
        let registry = unserved_registry_of(&main, 2)?;
        let workspace = registry
            .build_workspace(linked.clone())
            .await
            .map_err(|error| format!("build: {error:?}"))?;
        let cell = Arc::new(tokio::sync::OnceCell::new());
        cell.set(workspace)
            .map_err(|_| "workspace cell must be empty")?;
        registry
            .workspaces
            .lock()
            .await
            .insert(linked.clone(), Arc::clone(&cell));
        let folder = same_file::Handle::from_path(&linked)?;
        let parked = parent.path().join("parked");
        std::fs::create_dir(&parked)?;
        for entry in std::fs::read_dir(&linked)? {
            let entry = entry?;
            std::fs::rename(entry.path(), parked.join(entry.file_name()))?;
        }
        rift_history::fixture::git(&main, &["worktree", "prune"]);
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().ok_or("worktree path")?,
                "HEAD",
            ],
        );
        assert_eq!(folder, same_file::Handle::from_path(&linked)?);
        let refusal = registry
            .active_workspace(&linked, &cell, |_| ())
            .await
            .err()
            .ok_or("the old service cannot read the new worktree")?;
        assert_eq!(refusal, super::WORKSPACE_CHANGING);
        registry.evict_released().await;
        assert!(!registry.workspaces.lock().await.contains_key(&linked));
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// Worktrees are added, read, and removed one after another while the server watches them.
    /// Every removal deletes its worktree whole, although each deleted file is a change the
    /// server captures.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_worktree_added_beside_a_server_is_removed_whole()
    -> Result<(), Box<dyn std::error::Error>> {
        const ROUNDS: usize = 12;
        const FOLDERS: usize = 40;
        const FOLDER_FILES: usize = 20;

        let _log = diagnostic_log()?;
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path())?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        for folder in 0..FOLDERS {
            let folder = main.join(format!("folder_{folder}"));
            std::fs::create_dir(&folder)?;
            for file in 0..FOLDER_FILES {
                std::fs::write(folder.join(format!("file_{file}.txt")), "a note\n")?;
            }
        }
        rift_history::fixture::commit_all(&main, "add notes");
        let server = repository_server(&main).await?;
        let _ = repository_symbol(&server, &main, "amber").await?;

        for round in 0..ROUNDS {
            let parent = tempfile::tempdir()?;
            let linked = add_linked_worktree(&main, parent.path())?;
            let _ = repository_symbol(&server, &linked, "amber").await?;
            let (root, removed) = (main.clone(), linked.clone());
            tokio::task::spawn_blocking(move || {
                let removed = removed.to_str().expect("temporary path is UTF-8");
                rift_history::fixture::git(&root, &["worktree", "remove", removed]);
            })
            .await
            .map_err(|error| format!("removal {round} of {ROUNDS} failed: {error}"))?;
            assert!(!linked.exists(), "removal {round} left the folder behind");
        }

        let _ = repository_symbol(&server, &main, "amber").await?;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(STEP_MAX).await;
        stopped?;
        Ok(())
    }

    /// A worktree leaves while the system holds the release of its file watcher, a read serves
    /// it again meanwhile, and the server stops.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_worktree_and_the_server_stop_while_the_system_holds_their_watchers()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_main_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        // No background check beside the one the watcher's start makes due.
        crate::server::hermetic_workspace(&main, "[server]\nvalidation_interval = \"1h\"\n")?;
        let server = repository_server(&main).await?;
        let registry = Arc::clone(
            server
                .repository_workspaces
                .as_ref()
                .ok_or("repository server must retain its workspace registry")?,
        );
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        let cell = registry
            .workspaces
            .lock()
            .await
            .get(&linked)
            .cloned()
            .ok_or("the read worktree is held")?;
        let validation = Arc::clone(
            &cell
                .get()
                .ok_or("the read worktree is built")?
                .supervisor
                .validation,
        );
        // Nothing reads the worktree from here on, so the epoch moves once its watcher runs.
        let before = validation
            .observed_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        // The system can start a watch late while it is busy.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut number = 0;
        while validation
            .observed_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            == before
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the worktree's watcher tells of a change"
            );
            std::fs::write(
                linked.join("lib.rs"),
                format!("pub fn cedar() {{}}\npub fn cedar_{number}() {{}}\n"),
            )?;
            number += 1;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        drop(validation);

        let held = crate::validation::release_hold::hold();
        registry
            .release_oldest(&linked, &cell)
            .await
            .map_err(|error| format!("the worktree stops: {error:?}"))?;
        drop(cell);
        assert!(
            !retained_workspaces(&registry).await.0.contains(&linked),
            "the worktree left the registry"
        );
        let deadline = tokio::time::Instant::now() + STEP_MAX;
        while crate::validation::release_hold::unreleased() < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the worktree's watcher waits behind the held release"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        std::fs::write(linked.join("lib.rs"), "pub fn birch() {}\n")?;
        let _ = repository_symbol(&server, &linked, "birch").await?;
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        drop(held);
        Ok(())
    }

    /// A worktree leaves while the start of its file watcher is held. The watcher that starts
    /// afterwards is released.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_worktree_stops_while_its_watcher_starts() -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_main_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let registry = Arc::clone(
            server
                .repository_workspaces
                .as_ref()
                .ok_or("repository server must retain its workspace registry")?,
        );
        let start = crate::validation::watcher_hold::hold(&linked);
        let _ = repository_symbol(&server, &linked, "cedar").await?;
        let deadline = tokio::time::Instant::now() + STEP_MAX;
        while !start.reached() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the watcher's start reaches the hold"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let cell = registry
            .workspaces
            .lock()
            .await
            .get(&linked)
            .cloned()
            .ok_or("the read worktree is held")?;
        registry
            .release_oldest(&linked, &cell)
            .await
            .map_err(|error| format!("the worktree stops: {error:?}"))?;
        drop(cell);
        assert!(
            !retained_workspaces(&registry).await.0.contains(&linked),
            "the worktree left the registry"
        );

        let release = crate::validation::release_hold::hold();
        drop(start);
        // The system can start a watch late while it is busy.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while crate::validation::release_hold::unreleased() < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the watcher that started late goes to its release"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(release);
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// The rows every table of the SQLite database at `path` holds, read without a write.
    fn stored_rows(path: &Path) -> Result<i64, Box<dyn std::error::Error>> {
        let connection = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let tables = connection
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut rows = 0_i64;
        for table in tables {
            rows += connection.query_row::<i64, _, _>(
                &format!("SELECT count(*) FROM \"{table}\""),
                [],
                |row| row.get::<_, i64>(0),
            )?;
        }
        Ok(rows)
    }

    /// Syncs `unread` and waits for the sync to end, while `held` are read: nothing reads
    /// `unread`, since the request that starts the sync ends at once and its polls go to
    /// the sync directly. Answers the instant that request ended, the stored index file
    /// of the repository, and the rows it holds once the sync succeeded.
    async fn sync_without_reads(
        server: &HttpServer,
        registry: &super::RepositoryWorkspaceRegistry,
        held: [&Path; 2],
        unread: &Path,
    ) -> Result<(tokio::time::Instant, std::path::PathBuf, i64), Box<dyn std::error::Error>> {
        use rift_protocol::lock::{IndexJobState, IndexSyncMode, IndexSyncRequest};

        let [main, linked] = held;
        let lock = recorded_lock(server);
        let mut sync = crate::request_index_sync(
            &lock,
            unread,
            IndexSyncRequest {
                mode: IndexSyncMode::Initial,
                max_revisions: Some(1),
            },
        )
        .await
        .map_err(|failure| failure.to_string())?;
        // The last request on the worktree has ended: its idle time runs from here.
        let started = tokio::time::Instant::now();
        let syncs = {
            let cell = registry
                .workspaces
                .lock()
                .await
                .get(unread)
                .cloned()
                .ok_or("the sync admitted its worktree")?;
            cell.get()
                .ok_or("the sync built its worktree")?
                .syncs
                .clone()
        };
        let sync_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !sync.state.ended() {
            if tokio::time::Instant::now() >= sync_deadline {
                return Err("the sync of the unread worktree did not end".into());
            }
            // Reads of the others keep the process serving while the sync runs.
            let (main_read, linked_read) = tokio::join!(
                repository_symbol(server, main, "amber"),
                repository_symbol(server, linked, "cedar")
            );
            let _ = (main_read?, linked_read?);
            tokio::time::sleep(Duration::from_millis(200)).await;
            sync = syncs
                .status(sync.id)
                .ok_or("the server retains the sync it ran")?;
        }
        assert_eq!(
            (sync.state, &sync.failure),
            (IndexJobState::Succeeded, &None),
            "the sync ends as asked before the release: {sync:?}"
        );
        assert!(
            sync.files > 0 && sync.symbols > 0,
            "the sync indexed the worktree: {sync:?}"
        );
        let stored = rift_index::WorkspaceContentCache::repository_database_path(unread)?
            .ok_or("the worktree belongs to a repository")?;
        let rows_before = stored_rows(&stored)?;
        assert!(rows_before > 0, "the sync stored its index rows");
        Ok((started, stored, rows_before))
    }

    /// A worktree synced without a read leaves memory after the idle timeout and keeps its
    /// index on disk; the main worktree and a worktree read every 200 ms stay held.
    #[tokio::test]
    async fn a_worktree_nobody_reads_is_released_and_the_read_ones_stay_held()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_main_directory, linked_parent, main, linked) = main_and_linked_worktree()?;
        crate::server::hermetic_workspace(&main, "[server]\ntimeouts.idle = \"3s\"\n")?;
        let unread_parent = tempfile::tempdir()?;
        let unread = unread_parent.path().join("unread");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                unread.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        let unread = std::fs::canonicalize(unread)?;
        let server = repository_server(&main).await?;
        let registry = Arc::clone(
            server
                .repository_workspaces
                .as_ref()
                .ok_or("repository server must retain its workspace registry")?,
        );
        assert_eq!(registry.settings.idle_timeout(), Duration::from_secs(3));
        let (main_read, linked_read) = tokio::join!(
            repository_symbol(&server, &main, "amber"),
            repository_symbol(&server, &linked, "cedar")
        );
        let _ = (main_read?, linked_read?);
        let (started, stored, rows_before) = Box::pin(sync_without_reads(
            &server,
            &registry,
            [&main, &linked],
            &unread,
        ))
        .await?;
        let bound = registry.settings.idle_timeout() + super::IDLE_EVICTION_TICK * 3;
        loop {
            // Together, so neither waits idle behind the other under load.
            let (main_read, linked_read) = tokio::join!(
                repository_symbol(&server, &main, "amber"),
                repository_symbol(&server, &linked, "cedar")
            );
            let _ = (main_read?, linked_read?);
            let retained = retained_workspaces(&registry).await.0;
            if !retained.contains(&unread) {
                assert!(
                    retained.contains(&main) && retained.contains(&linked),
                    "the read worktrees stay held: {retained:?}"
                );
                break;
            }
            assert!(
                started.elapsed() < bound + STEP_MAX,
                "the unread worktree is released: {retained:?}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(
            started.elapsed() >= registry.settings.idle_timeout(),
            "the release waits out the idle timeout"
        );
        let held = retained_workspaces(&registry).await.0.len();
        let reported = crate::request_status(&recorded_lock(&server), &main)
            .await
            .ok_or("the server answers its status")?;
        let alternate_root = main
            .join("..")
            .join(main.file_name().ok_or("root directory name")?);
        let alternate = crate::request_status(&recorded_lock(&server), &alternate_root)
            .await
            .ok_or("the alternate root spelling answers its status")?;
        assert_eq!(alternate.index, reported.index);
        assert!(alternate.index.is_some());
        assert_eq!(
            reported.held_workspaces,
            u64::try_from(held).ok(),
            "the status counts the slots the registry holds, not the released worktree"
        );
        assert!(
            stored_rows(&stored)? >= rows_before,
            "the released worktree keeps its index on disk"
        );
        // Reopened, the worktree answers from the stored index.
        repository_symbol(&server, &unread, "amber").await?;
        assert!(
            retained_workspaces(&registry).await.0.contains(&unread),
            "a read admits the released worktree again"
        );
        drop(linked_parent);
        server.stop.cancel();
        let (_deadline, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        Ok(())
    }

    /// Failure bound on one step; never a way to order two events.
    const STEP_MAX: Duration = Duration::from_secs(10);

    /// A workspace at `root` holding one committed source file, and its canonical root.
    fn committed_workspace(root: &Path) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        let root = std::fs::canonicalize(root)?;
        crate::server::hermetic_workspace(&root, "")?;
        std::fs::write(root.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "add workspace source");
        Ok(root)
    }

    /// The registry a repository server on `root` builds, with no server around it, so no
    /// idle watch evicts a workspace on its own.
    fn unserved_registry(
        root: &Path,
    ) -> Result<super::RepositoryWorkspaceRegistry, Box<dyn std::error::Error>> {
        unserved_registry_of(root, 1)
    }

    /// [`unserved_registry`] holding at most `workspaces` worktrees.
    fn unserved_registry_of(
        root: &Path,
        workspaces: u64,
    ) -> Result<super::RepositoryWorkspaceRegistry, Box<dyn std::error::Error>> {
        let server_configuration = rift_protocol::configuration::ServerConfiguration {
            workspaces,
            ..crate::validation::ConfigurationState::accept(root).server_configuration()
        };
        Ok(super::RepositoryWorkspaceRegistry {
            storage_refusals: std::sync::Mutex::default(),
            settings: crate::server_settings::ServerSettings::new(server_configuration.clone()),
            configuration_moved: Arc::default(),
            peers: crate::peers::PeerIndexes::new(root),
            authority_root: root.to_path_buf(),
            common_directory: root.to_path_buf(),
            identity_checks: super::WorkspaceIdentity::pool()?,
            lanes: crate::blocking::WorkerLanes::for_configuration(
                &server_configuration,
                Some(root),
            )?,
            limits: WorkspaceIndexLimits::default(),
            checkout: BuildCheckout::Unversioned,
            stop: CancellationToken::new(),
            build_gate: tokio::sync::Mutex::new(()),
            worktree_changes: Arc::default(),
            release_gate: tokio::sync::Mutex::new(()),
            workspaces: tokio::sync::Mutex::default(),
            databases: Arc::default(),
            stopped_readings: std::sync::Mutex::default(),
            restart: super::ServerRestart::default(),
        })
    }

    #[tokio::test]
    async fn unloaded_package_candidates_do_not_admit_a_checkout()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let registry = Arc::new(unserved_registry(&root)?);
        let deadline = crate::server::RequestDeadline::starting(Duration::from_secs(10));
        assert!(
            registry
                .package_workspace(&root, true, deadline)
                .await
                .map_err(|error| error.1)?
                .is_none()
        );
        assert!(registry.workspaces.lock().await.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn an_explicit_package_checkout_obeys_repository_admission()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        let mut registry = unserved_registry_of(&main, 1)?;
        registry.common_directory = std::fs::canonicalize(main.join(".git"))?;
        let registry = Arc::new(registry);
        registry
            .workspaces
            .lock()
            .await
            .insert(main, Arc::new(tokio::sync::OnceCell::new()));
        let deadline = crate::server::RequestDeadline::starting(Duration::from_secs(10));
        let Err(refused) = registry.package_workspace(&linked, false, deadline).await else {
            return Err("package admission must be refused".into());
        };
        assert_eq!(refused, super::WORKSPACE_MAIN_ONLY);
        assert_eq!(registry.workspaces.lock().await.len(), 1);
        Ok(())
    }

    fn write_repository_package(root: &Path, version: &str) -> Result<(), std::io::Error> {
        std::fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname='workspace_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n[dependencies]\ndemo='={version}'\n"
            ),
        )?;
        std::fs::write(
            root.join("Cargo.lock"),
            format!(
                "version = 3\n[[package]]\nname = 'workspace_fixture'\nversion = '1.0.0'\ndependencies = ['demo']\n[[package]]\nname = 'demo'\nversion = '{version}'\nsource = 'registry+https://github.com/rust-lang/crates.io-index'\n"
            ),
        )
    }

    #[tokio::test]
    async fn direct_package_queries_require_worktrees_for_project_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        for (root, version) in [(&main, "1.0.0"), (&linked, "2.0.0")] {
            write_repository_package(root, version)?;
        }
        let server = repository_server(&main).await?;
        assert_repository_symbol(&repository_symbol(&server, &main, "amber").await?, "amber")?;
        assert_repository_symbol(
            &repository_symbol(&server, &linked, "cedar").await?,
            "cedar",
        )?;
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&main.to_string_lossy())?,
        );
        let client = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
        for (query, context) in [
            (
                "SELECT ?id { ?id a :Symbol }",
                "package=pkg:cargo/demo@2.0.0",
            ),
            (
                "SELECT ?id { SERVICE :search { ?hit :pattern 'cedar'; :scope 'local'; :symbol ?id } }",
                "package=pkg:cargo/demo@2.0.0",
            ),
            (
                "SELECT ?id { SERVICE :search { ?hit :pattern 'cedar'; :scope 'local'; :context 'package=pkg:cargo/demo@2.0.0'; :symbol ?id } }",
                "worktree=.",
            ),
        ] {
            let response = client
                .call_tool(CallToolRequestParams::new("search").with_arguments(
                    serde_json::from_value(serde_json::json!({"query":query,"context":context}))?,
                ))
                .await?;
            assert_eq!(response.is_error, Some(true), "{response:?}");
            let metadata = response.meta.ok_or("context refusal")?;
            assert_eq!(
                metadata.0["rift/error"]["identity"], "rift.server.context_required",
                "{query}"
            );
        }
        let query = "SELECT ?id { ?id a :Symbol; :name 'cedar' }";
        let response = client.call_tool(CallToolRequestParams::new("search").with_arguments(serde_json::from_value(serde_json::json!({"query":query,"context":"worktree=linked&package=pkg:cargo/demo@2.0.0"}))?)).await?;
        assert_ne!(response.is_error, Some(true), "{response:?}");
        let value = response.structured_content.ok_or("selected rows")?;
        assert_eq!(
            value["answer"]["bindings"]
                .as_array()
                .ok_or("bindings")?
                .len(),
            1
        );
        assert_eq!(
            value["context"]["worktree"],
            rift_history::fixture::printed_folder(&linked)
        );
        let refused = client.call_tool(CallToolRequestParams::new("search").with_arguments(serde_json::from_value(serde_json::json!({"query":query,"context":"worktree=.&package=pkg:cargo/demo@2.0.0"}))?)).await?;
        let value = refused.structured_content.ok_or("selection refusal")?;
        assert_eq!(value["outcome"], "unavailable");
        assert_eq!(value["reason"], "selection");
        client.cancel().await?;
        stop_server(server).await
    }

    /// With one place, held by main, a package question for a linked worktree names the
    /// setting to raise.
    #[tokio::test]
    async fn a_package_question_names_the_setting_that_allows_one_worktree()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, _linked) = main_and_linked_worktree()?;
        write_repository_package(&main, "1.0.0")?;
        crate::server::hermetic_workspace(&main, "[server]\nworkspaces = 1\n")?;
        let server = repository_server(&main).await?;
        assert_repository_symbol(&repository_symbol(&server, &main, "amber").await?, "amber")?;
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&main.to_string_lossy())?,
        );
        let client = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
        let refused =
            client
                .call_tool(CallToolRequestParams::new("search").with_arguments(
                    serde_json::from_value(serde_json::json!({
                        "query": "SELECT ?id { ?id a :Symbol }",
                        "context": "worktree=linked&package=pkg:cargo/demo@1.0.0"
                    }))?,
                ))
                .await?;
        assert_eq!(refused.is_error, Some(true), "{refused:?}");
        let text = format!("{refused:?}");
        assert!(
            text.contains("set server.workspaces to at least 2 to read another worktree"),
            "{text}"
        );
        client.cancel().await?;
        stop_server(server).await
    }

    #[tokio::test]
    async fn global_package_services_select_their_own_loaded_checkouts()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        for (root, version) in [(&main, "1.0.0"), (&linked, "2.0.0")] {
            write_repository_package(root, version)?;
        }
        let server = repository_server(&main).await?;
        assert_repository_symbol(&repository_symbol(&server, &main, "amber").await?, "amber")?;
        assert_repository_symbol(
            &repository_symbol(&server, &linked, "cedar").await?,
            "cedar",
        )?;
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&main.to_string_lossy())?,
        );
        let client = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
        let query = "SELECT ?symbol {             SERVICE :search { ?a :query 'beacon'; :scope 'global'; :target 'symbol'; :context 'package=pkg:cargo/demo@1.0.0'; :symbol ?symbol }             SERVICE :search { ?b :query 'beacon'; :scope 'global'; :target 'symbol'; :context 'package=pkg:cargo/demo@2.0.0'; :symbol ?symbol } }";
        let response = client
            .call_tool(
                CallToolRequestParams::new("search").with_arguments(serde_json::from_value(
                    serde_json::json!({"query":query,"context":"worktree=."}),
                )?),
            )
            .await?;
        assert_ne!(response.is_error, Some(true), "{response:?}");
        let value = response.structured_content.ok_or("service contexts")?;
        assert_eq!(
            value["contexts"][0]["context"]["worktree"],
            rift_history::fixture::printed_folder(&main),
            "{value}"
        );
        assert_eq!(
            value["contexts"][1]["context"]["worktree"],
            rift_history::fixture::printed_folder(&linked),
            "{value}"
        );
        assert_eq!(
            value["answer"]["bindings"]
                .as_array()
                .ok_or("bindings")?
                .len(),
            0
        );
        client.cancel().await?;
        stop_server(server).await
    }

    #[tokio::test]
    async fn retained_package_service_pages_keep_their_first_context()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        for (root, version) in [(&main, "1.0.0"), (&linked, "2.0.0")] {
            write_repository_package(root, version)?;
        }
        std::fs::write(
            linked.join("lib.rs"),
            "pub fn cedar() {}\npub fn spruce() {}\n",
        )?;
        let server = repository_server(&main).await?;
        assert_repository_symbol(&repository_symbol(&server, &main, "amber").await?, "amber")?;
        assert_repository_symbol(
            &repository_symbol(&server, &linked, "cedar").await?,
            "cedar",
        )?;
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&main.to_string_lossy())?,
        );
        let client = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
        let query = "SELECT ?id { SERVICE :search { ?hit :pattern 'pub fn'; :scope 'local'; :target 'symbol'; :context 'worktree=linked&package=pkg:cargo/demo@2.0.0'; :symbol ?id } }";
        let call = |page| {
            CallToolRequestParams::new("search").with_arguments(serde_json::from_value(serde_json::json!({"query":query,"context":"worktree=.","max_results":1,"page":page})).expect("page arguments"))
        };
        let first = client
            .call_tool(call(1))
            .await?
            .structured_content
            .ok_or("first page")?;
        assert_eq!(first["total"], 2, "{first}");
        assert_eq!(
            first["contexts"][0]["context"]["worktree"],
            rift_history::fixture::printed_folder(&linked)
        );
        rift_history::fixture::commit_all(&linked, "record declarations");
        let second = client
            .call_tool(call(2))
            .await?
            .structured_content
            .ok_or("second page")?;
        assert_eq!(second["contexts"], first["contexts"]);
        assert_ne!(second["answer"]["bindings"], first["answer"]["bindings"]);
        client.cancel().await?;
        stop_server(server).await
    }

    #[tokio::test]
    async fn package_retrieval_skips_a_broken_implicit_configuration()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        for (root, version) in [(&main, "1.0.0"), (&linked, "2.0.0")] {
            write_repository_package(root, version)?;
        }
        let server = repository_server(&main).await?;
        assert_repository_symbol(&repository_symbol(&server, &main, "amber").await?, "amber")?;
        assert_repository_symbol(
            &repository_symbol(&server, &linked, "cedar").await?,
            "cedar",
        )?;
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://127.0.0.1:{}/api/mcp",
            server.port()
        ));
        config.auth_header = Some(server.token().to_owned());
        config.custom_headers.insert(
            HeaderName::from_static(WORKSPACE_ROOT_HEADER),
            HeaderValue::from_str(&main.to_string_lossy())?,
        );
        let client = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
        std::fs::write(main.join("rift.toml"), "not valid TOML = [")?;
        let call = |context| {
            CallToolRequestParams::new("search_retrieval").with_arguments(
                serde_json::from_value(
                    serde_json::json!({"query":"beacon","scope":"global","context":context}),
                )
                .expect("retrieval arguments"),
            )
        };
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()?;
        let response = client
            .call_tool(call("package=pkg:cargo/demo@2.0.0"))
            .await?;
        assert_ne!(response.is_error, Some(true), "{response:?}");
        let selected = response
            .meta
            .as_ref()
            .and_then(|meta| meta.0.get(crate::server::candidates::RETRIEVAL_CONTEXT_KEY))
            .ok_or("selected retrieval context")?;
        assert_eq!(
            selected["worktree"],
            rift_history::fixture::printed_folder(&linked)
        );
        drop(recorder);
        assert!(
            drain
                .queued_records()
                .iter()
                .any(|record| record.message() == "a package context could not be read")
        );
        let refused = client
            .call_tool(call("worktree=.&package=pkg:cargo/demo@2.0.0"))
            .await?;
        assert_eq!(refused.is_error, Some(true));
        client.cancel().await?;
        stop_server(server).await
    }

    #[tokio::test]
    async fn an_opening_package_workspace_returns_the_preparing_refusal()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked) = main_and_linked_worktree()?;
        let mut registry = unserved_registry_of(&main, 2)?;
        registry.common_directory = std::fs::canonicalize(main.join(".git"))?;
        let registry = Arc::new(registry);
        let gate = registry.build_gate.lock().await;
        let deadline = crate::server::RequestDeadline::starting(Duration::ZERO);
        let mut opening = Box::pin(registry.package_workspace(&linked, false, deadline));
        std::future::poll_fn(|context| {
            let std::task::Poll::Ready(answer) = opening.as_mut().poll(context) else {
                panic!("a spent opening deadline must answer preparing");
            };
            match answer {
                Err(refused) => assert_eq!(refused, super::WORKSPACE_PREPARING),
                Ok(_) => panic!("the workspace is still opening"),
            }
            std::task::Poll::Ready(())
        })
        .await;
        drop(opening);
        drop(gate);
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// The fields of the one `lock.wait` record among `records`.
    fn lock_wait(
        records: &[rift_tracing::LogRecord],
    ) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let mut waits = records
            .iter()
            .filter(|record| record.message() == "lock.wait");
        let wait = waits.next().ok_or("the wait closed with a record")?;
        assert!(waits.next().is_none(), "one wait, one record");
        Ok(serde_json::from_str(wait.fields())?)
    }

    /// While a whole build of a linked worktree runs a long batch at asked priority, a read
    /// of the indexed main worktree after an edit answers from the edited file.
    #[tokio::test]
    async fn a_read_after_an_edit_answers_while_another_worktree_builds()
    -> Result<(), Box<dyn std::error::Error>> {
        let _log = diagnostic_log()?;
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let server = repository_server(&main).await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("repository server must retain its workspace registry")?;
        let _ = repository_symbol(&server, &main, "amber").await?;
        let cell = registry
            .workspaces
            .lock()
            .await
            .get(&main)
            .cloned()
            .ok_or("the main worktree is retained")?;
        let gate = cell
            .get()
            .ok_or("the main worktree is built")?
            .server
            .collection_gate()
            .clone();
        let cancellation = CancellationToken::new();
        let whole = gate.build(&linked, crate::collection_gate::CollectionPriority::Asked);
        let batch = tokio::time::timeout(STEP_MAX, whole.turn(&cancellation))
            .await?
            .ok_or("the whole build takes the lane")?;
        std::fs::write(
            main.join("lib.rs"),
            "pub fn birch() {}\npub fn amber() {}\n",
        )?;
        let answer = repository_symbol(&server, &main, "birch").await?;
        assert_repository_symbol(&answer, "birch")?;
        // Only now does the batch end: the read did not wait for it.
        drop(batch);
        drop(whole);
        stop_server(server).await
    }

    /// A workspace build waiting at the build gate when the server stops names itself and
    /// the build holding the gate, and its wait ends cancelled.
    #[tokio::test]
    async fn a_build_gate_wait_the_stop_ends_names_the_build_holding_the_gate()
    -> Result<(), Box<dyn std::error::Error>> {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let registry = unserved_registry(directory.path())?;
        let gate = rift_tracing::traced!("index.build", async {
            rift_tracing::lock(super::REPOSITORY_BUILD_GATE_LOCK)
                .acquire(registry.build_gate.lock())
                .await
        })
        .await;
        let mut waiter = std::pin::pin!(rift_tracing::traced!(
            component = "mcp",
            operation = "tools/call",
            async {
                registry
                    .build_workspace(directory.path().to_path_buf())
                    .await
                    .map(drop)
            }
        ));
        let pending = tokio::select! {
            biased;
            _ = waiter.as_mut() => false,
            () = std::future::ready(()) => true,
        };
        assert!(pending, "the holder keeps the build gate");
        registry.stop.cancel();
        let refusal = waiter.await.expect_err("a stopping server builds nothing");
        assert_eq!(refusal, super::RepositoryWorkspaceRegistry::stopping());
        drop(gate);
        drop(recorder);

        let wait = lock_wait(&drain.queued_records())?;
        assert_eq!(
            wait["lock.name"],
            super::REPOSITORY_BUILD_GATE_LOCK,
            "{wait}"
        );
        assert_eq!(wait["waiter"], "tools/call", "{wait}");
        assert_eq!(wait["holder"], "index.build", "{wait}");
        assert_eq!(wait["outcome"], "cancelled", "{wait}");
        Ok(())
    }

    /// A workspace whose repository index cannot open is refused, never served, and the
    /// refusal releases its store lease.
    #[tokio::test]
    async fn a_workspace_whose_repository_index_cannot_open_is_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        // A Git workspace opens the repository index in the common Git directory.
        let index = rift_index::WorkspaceContentCache::repository_database_path(&root)?
            .ok_or("repository index path")?;
        std::fs::create_dir_all(index)?;
        let registry = unserved_registry(&root)?;

        let Err(refused) = registry.build_workspace(root.clone()).await else {
            return Err("a directory is not a database, so the workspace is refused".into());
        };

        assert_eq!(
            refused,
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "workspace build failed"
            )
        );
        let _lease =
            super::claim(&root).expect("a refused build releases the store lease before answering");
        Ok(())
    }

    /// #2066: retained storage failures name the same database on MCP and status routes.
    #[tokio::test]
    async fn a_metrics_open_refusal_reaches_mcp_and_status()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let metrics = root.join(".rift/metrics");
        std::fs::create_dir_all(&metrics)?;
        let mut registry = unserved_registry(&root)?;
        registry.common_directory = rift_history::Repository::open(&root)?
            .common_directory()
            .to_path_buf();
        let registry = Arc::new(registry);
        let request = axum::http::Request::builder()
            .uri(crate::http::MCP_PATH)
            .header(
                crate::http::WORKSPACE_ROOT_HEADER,
                root.to_str().ok_or("root text")?,
            )
            .body(axum::body::Body::empty())?;
        let response = registry.route(request).await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let body = axum::body::to_bytes(response.into_body(), 65536).await?;
        let refusal: crate::storage::refusal::StorageRefusal = serde_json::from_slice(&body)?;
        let error = refusal.error();
        assert_eq!(
            error.slug(),
            rift_error::errors::index::database_failed::SLUG
        );
        assert!(error.to_string().contains(&metrics.display().to_string()));
        assert!(!rift_error::causes(&error).is_empty());
        let _lease = super::claim(&root)?;
        let status = registry
            .status(Some(root.clone()), &crate::http::IdleTracker::new())
            .await;
        assert_eq!(status.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, axum::body::to_bytes(status.into_body(), 65536).await?);
        Ok(())
    }

    #[tokio::test]
    async fn storage_refusal_survives_a_failed_stderr_write()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let registry = unserved_registry(directory.path())?;
        let error = rift_error::errors::index::database_failed()
            .database("metrics")
            .path(directory.path().join("metrics"))
            .source(std::io::Error::other("disk full"))
            .error();
        let mut unwritable = &mut [][..];
        registry.record_storage_refusal_to(directory.path(), &error, &mut unwritable);
        assert!(registry.storage_refusal(directory.path()).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn a_new_claim_clears_the_previous_storage_refusal()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let registry = unserved_registry(&root)?;
        let error = rift_error::errors::index::database_failed()
            .database("metrics")
            .path(root.join("metrics"))
            .source(std::io::Error::other("disk full"))
            .error();
        registry.record_storage_refusal_to(&root, &error, &mut std::io::sink());
        let _held = super::claim(&root)?;
        assert!(registry.build_workspace(root.clone()).await.is_err());
        assert!(registry.storage_refusal(&root).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn status_of_an_unresolved_root_uses_no_read_worker()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let registry = Arc::new(unserved_registry(directory.path())?);
        let count = u32::try_from(registry.lanes.read.rayon_pool.current_num_threads())?;
        let _held = Arc::clone(&registry.lanes.read.operations)
            .acquire_many_owned(count)
            .await?;
        let state = super::RepositoryRouterState {
            registry,
            stop: CancellationToken::new(),
            idle: Arc::new(crate::http::IdleTracker::new()),
        };
        let missing = directory.path().join("missing");
        let request = axum::http::Request::builder()
            .header(
                crate::http::WORKSPACE_ROOT_HEADER,
                missing.to_str().ok_or("path")?,
            )
            .body(axum::body::Body::empty())?;
        let mut status = Box::pin(super::repository_status(
            axum::extract::State(state),
            request,
        ));
        let std::task::Poll::Ready(answer) = futures_util::poll!(status.as_mut()) else {
            return Err("status must not wait for workspace admission".into());
        };
        assert_eq!(answer.status(), axum::http::StatusCode::OK);
        Ok(())
    }

    /// The release of the oldest workspace waits for the release pass that runs, and stops
    /// nothing when that pass released the workspace first.
    #[tokio::test]
    async fn the_oldest_workspace_is_released_once() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let registry = unserved_registry(&root)?;
        let cell = registry
            .workspace_cell(&root, asked())
            .await
            .map_err(|error| format!("{error:?}"))?;
        let workspace = cell
            .get_or_try_init(|| registry.build_workspace(root.clone()))
            .await
            .map_err(|error| format!("{error:?}"))?;
        let pass = registry.release_gate.lock().await;
        {
            let mut release = std::pin::pin!(registry.release_oldest(&root, &cell));
            let waits = std::future::poll_fn(|context| {
                std::task::Poll::Ready(release.as_mut().poll(context).is_pending())
            })
            .await;
            assert!(waits, "the release waits for the pass");
            registry.workspaces.lock().await.remove(&root);
            drop(pass);
            tokio::time::timeout(STEP_MAX, release)
                .await?
                .map_err(|error| format!("{error:?}"))?;
        }
        assert!(
            workspace.lease.lock().await.is_some(),
            "the workspace the pass released is not stopped again"
        );
        registry
            .workspaces
            .lock()
            .await
            .insert(root.clone(), Arc::clone(&cell));
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// A workspace whose storage opens and whose server build then fails is refused, and
    /// the refusal closes that storage and releases its store lease before it answers.
    #[tokio::test]
    async fn a_workspace_whose_build_fails_after_storage_opens_releases_its_lease()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        // Workspace storage leaves these tables alone. The repository content store cannot
        // rebuild the syntax table while another table references its stored row.
        let index = rift_index::WorkspaceContentCache::repository_database_path(&root)?
            .ok_or("repository index path")?;
        std::fs::create_dir_all(index.parent().ok_or("repository index directory")?)?;
        rusqlite::Connection::open(&index)?.execute_batch(
            "CREATE TABLE source_syntax (key BLOB PRIMARY KEY) WITHOUT ROWID;
                 INSERT INTO source_syntax VALUES(x'00');
                 CREATE TABLE syntax_reference(
                    source BLOB REFERENCES source_syntax(key) ON DELETE RESTRICT
                 );
                 INSERT INTO syntax_reference VALUES(x'00');",
        )?;
        // Storage alone opens over this file, so the refusal below comes from the build.
        drop(crate::WorkspaceStorage::open(&root).await?);
        let registry = unserved_registry(&root)?;

        let Err(refused) = registry.build_workspace(root.clone()).await else {
            return Err("the repository content store refuses the build".into());
        };

        assert_eq!(
            refused,
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "workspace build failed"
            )
        );
        let _lease =
            super::claim(&root).expect("a refused build releases the store lease before answering");
        Ok(())
    }

    /// An idle workspace whose stop fails stays retained, keeps its store lease, and
    /// records the failure. A task that never finishes is parked where the supervisor's
    /// own task runs, so the supervisor misses the stop deadline on every run; the paused
    /// clock carries the workspace past its idle deadline and the stop past its own.
    #[tokio::test]
    async fn an_idle_workspace_whose_stop_fails_stays_retained_and_records_the_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let mut registry = unserved_registry(&root)?;
        // The main worktree is never released for idleness, so the stuck one is another.
        registry.authority_root = directory.path().join("main");
        let cell = registry
            .workspace_cell(&root, asked())
            .await
            .map_err(|error| format!("{error:?}"))?;
        let workspace = cell
            .get_or_try_init(|| registry.build_workspace(root.clone()))
            .await
            .map_err(|error| format!("{error:?}"))?;
        // A request that reads starts the supervisor.
        workspace.server.supervise().await;
        let validation = &workspace.supervisor.validation;
        let stuck = tokio::spawn(std::future::pending::<()>());
        let supervisor_task = validation.task.lock().await.replace(stuck);
        let supervisor_task = supervisor_task.ok_or("the built workspace runs its supervisor")?;
        validation.cancellation.cancel();
        tokio::time::timeout(STEP_MAX, supervisor_task).await??;
        let idle_deadline = workspace
            .activity
            .idle_deadline(registry.settings.idle_timeout())
            .ok_or("no request is active")?;
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        tokio::time::pause();
        tokio::time::advance(idle_deadline.saturating_duration_since(tokio::time::Instant::now()))
            .await;
        registry.evict_released().await;

        assert!(
            registry.workspaces.lock().await.contains_key(&root),
            "a workspace whose stop failed stays retained"
        );
        assert!(
            workspace.lease.lock().await.is_some(),
            "a workspace whose stop failed keeps its store lease"
        );
        let mut failures = Vec::new();
        let mut released = false;
        for record in drain.queued_records() {
            match record.message() {
                "workspace shutdown failed" => failures.push(record),
                "workspace released" => released = true,
                _ => {}
            }
        }
        assert!(!released, "a workspace whose stop failed is not released");
        assert_eq!(failures.len(), 1, "one failed stop records one failure");
        assert_eq!(failures[0].level(), "warn");
        let fields = failures[0].fields();
        assert!(
            fields.contains("index supervisor shutdown"),
            "the record names the stage that failed: {fields}"
        );
        Ok(())
    }

    /// A repository shutdown stops every workspace at once: a workspace whose supervisor has
    /// not joined yet does not hold back the stop of a workspace after it. The held
    /// supervisor is released only once the other workspace has released its store lease,
    /// which a shutdown that stops workspaces one after another never reaches.
    #[tokio::test]
    async fn a_repository_shutdown_stops_every_workspace_at_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let held_root = directory.path().join("a-held");
        let ready_root = directory.path().join("b-ready");
        std::fs::create_dir_all(&held_root)?;
        std::fs::create_dir_all(&ready_root)?;
        let held_root = committed_workspace(&held_root)?;
        let ready_root = committed_workspace(&ready_root)?;
        let registry = unserved_registry_of(&held_root, 2)?;
        let mut cells = Vec::new();
        for root in [&held_root, &ready_root] {
            let cell = registry
                .workspace_cell(root, asked())
                .await
                .map_err(|error| format!("{error:?}"))?;
            cell.get_or_try_init(|| registry.build_workspace(root.clone()))
                .await
                .map_err(|error| format!("{error:?}"))?;
            cells.push(cell);
        }
        let held = cells[0].get().ok_or("the held workspace is built")?;
        let ready = cells[1].get().ok_or("the ready workspace is built")?;
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let holding = tokio::spawn(async move {
            let _ = released.await;
        });
        held.server.supervise().await;
        let validation = &held.supervisor.validation;
        let supervisor_task = validation.task.lock().await.replace(holding);
        let supervisor_task = supervisor_task.ok_or("the built workspace runs its supervisor")?;
        validation.cancellation.cancel();
        tokio::time::timeout(STEP_MAX, supervisor_task).await??;

        let deadline = tokio::time::Instant::now() + STEP_MAX;
        let (stopped, ready_released) = tokio::join!(registry.shutdown(deadline), async {
            let released_by = tokio::time::Instant::now() + STEP_MAX;
            let mut ready_released = false;
            while tokio::time::Instant::now() < released_by {
                if ready.lease.lock().await.is_none() {
                    ready_released = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            drop(release);
            ready_released
        });

        assert!(
            ready_released,
            "the ready workspace stops while the held one waits"
        );
        stopped?;
        assert!(
            held.lease.lock().await.is_none(),
            "the held workspace stops once released"
        );
        let readings = registry.take_stopped_readings();
        assert_eq!(
            (readings.index.len(), readings.metrics.len()),
            (2, 2),
            "the readings of each stopped workspace's databases stay for the final export"
        );
        Ok(())
    }

    /// Under the routing log drain, the records of one workspace's rebuild, which the
    /// supervisor's `index.build` span names, land in that workspace's store, and a record
    /// of the server itself, which names no workspace, lands in the store of the main
    /// worktree the server routes such records to.
    #[tokio::test]
    async fn a_routed_build_lands_in_its_workspace_and_server_records_in_the_main_worktree()
    -> Result<(), Box<dyn std::error::Error>> {
        const SERVER_RECORD: &str = "a record of the repository server itself";
        let directory = tempfile::tempdir()?;
        let main_root = directory.path().join("a-main");
        let other_root = directory.path().join("b-other");
        std::fs::create_dir_all(&main_root)?;
        std::fs::create_dir_all(&other_root)?;
        let main_root = committed_workspace(&main_root)?;
        let other_root = committed_workspace(&other_root)?;
        let (_recorder, drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_mcp=info")
            .install()?;
        let routing = rift_tracing::RunningLogDrain::spawn_routed(drain, 1_000);
        let registry = unserved_registry_of(&main_root, 2)?;
        registry.route_server_records();
        let mut cells = Vec::new();
        for root in [&main_root, &other_root] {
            let cell = registry
                .workspace_cell(root, asked())
                .await
                .map_err(|error| format!("{error:?}"))?;
            cell.get_or_try_init(|| registry.build_workspace(root.clone()))
                .await
                .map_err(|error| format!("{error:?}"))?;
            cells.push(cell);
        }
        let main = cells[0].get().ok_or("the main worktree is built")?;
        let other = cells[1].get().ok_or("the other workspace is built")?;
        // A request that reads starts each workspace's supervisor.
        main.server.supervise().await;
        other.server.supervise().await;

        // A source edit makes the other workspace's supervisor rebuild under its own
        // `index.build` span, whose close record names the workspace only through the span.
        // The watcher starts after the initial build, and only a read sees an edit before
        // it runs, so the edit repeats until the watcher reports one.
        let workspace = other_root.display().to_string();
        let other_build = |stored: &rift_tracing::StoredLogRecord| {
            let record = stored.record();
            if record.message() != "index.build" {
                return false;
            }
            let fields = log_fields(stored);
            fields["code.function.name"] == "rift_mcp::validation::rebuild_observed"
                && fields["workspace"] == workspace
        };
        let built_deadline = tokio::time::Instant::now() + STEP_MAX;
        for edit in 0_u32.. {
            std::fs::write(
                other_root.join("routed.rs"),
                format!("pub fn routed_{edit}() {{}}\n"),
            )?;
            let records = stored_records(&other.logs)?;
            if records.iter().any(other_build) {
                break;
            }
            if tokio::time::Instant::now() >= built_deadline {
                return Err(format!(
                    "the supervisor's build never reached the store of the workspace it \
                     names: {records:?}"
                )
                .into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        rift_tracing::info!(
            component = "mcp",
            "a record of the repository server itself"
        );

        let deadline = tokio::time::Instant::now() + STEP_MAX;
        for workspace in [main, other] {
            let consumer = workspace.log_consumer.lock().await.take();
            let consumer = consumer.ok_or("the routing drain started the workspace's consumer")?;
            assert_eq!(
                consumer.stop(deadline).await,
                None,
                "the consumer flushed by its deadline"
            );
        }
        let main_records = stored_records(&main.logs)?;
        let other_records = stored_records(&other.logs)?;
        assert!(
            other_records.iter().any(other_build),
            "the build's records reach the store of the workspace they name: {other_records:?}"
        );
        assert!(
            !main_records.iter().map(log_fields).any(|fields| {
                fields["workspace"] == workspace
                    || fields["nearest_span"]["fields"]["workspace"] == workspace
                    || fields["root_span"]["fields"]["workspace"] == workspace
            }),
            "no record of the other workspace's build reaches the main worktree's store: \
             {main_records:?}"
        );
        assert!(
            holds_message(&main_records, SERVER_RECORD),
            "a record that names no workspace reaches the main worktree's store: {main_records:?}"
        );
        assert!(
            !holds_message(&other_records, SERVER_RECORD),
            "a record that names no workspace stays out of the other workspace's store: \
             {other_records:?}"
        );
        registry.shutdown(deadline).await?;
        let _ = routing.stop(deadline).await;
        Ok(())
    }

    /// The newest records `logs` holds, read back from the store.
    fn stored_records(
        logs: &rift_tracing::LogStore,
    ) -> Result<Vec<rift_tracing::StoredLogRecord>, Box<dyn std::error::Error>> {
        Ok(logs
            .reader()
            .connect()
            .and_then(|reads| reads.recent(&rift_tracing::LogQuery::newest(1_000)))
            .map_err(|error| format!("{error:?}"))?)
    }

    /// Whether one of `records` carries `message`.
    fn holds_message(records: &[rift_tracing::StoredLogRecord], message: &str) -> bool {
        records
            .iter()
            .any(|stored| stored.record().message() == message)
    }

    /// The fields of a stored event or span.
    fn log_fields(stored: &rift_tracing::StoredLogRecord) -> serde_json::Value {
        serde_json::from_str(stored.record().fields()).expect("log fields are JSON")
    }

    /// A first request gives up its place when its admission time ends.
    #[tokio::test(start_paused = true)]
    async fn an_admission_wait_past_the_index_deadline_ends_timed_out_and_is_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let registry = unserved_registry(directory.path())?;
        let permits = registry.lanes.read.operations.available_permits();
        let holder = Arc::clone(&registry.lanes.read.operations)
            .acquire_many_owned(u32::try_from(permits)?)
            .await?;
        let refusal = rift_tracing::traced!(component = "mcp", operation = "tools/call", async {
            registry
                .admitted_cell(
                    directory.path(),
                    super::Admission::Read {
                        deadline: super::Instant::now() + Duration::from_millis(25),
                    },
                )
                .await
        })
        .await
        .err()
        .ok_or("the holder keeps every read permit past the admission deadline")?;
        drop(holder);
        drop(recorder);

        assert_eq!(
            refusal,
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "repository admission timed out"
            )
        );
        let wait = lock_wait(&drain.queued_records())?;
        assert_eq!(
            wait["lock.name"],
            <crate::blocking::Read as crate::blocking::LaneKind>::LOCK,
            "{wait}"
        );
        assert_eq!(wait["outcome"], "timeout", "{wait}");
        Ok(())
    }

    /// A workspace whose build is refused, here because another process holds its
    /// election, answers the refusal, records it as a `warn`, and leaves no workspace
    /// registered for the root.
    #[tokio::test]
    async fn a_refused_workspace_build_is_recorded_and_leaves_no_workspace_registered()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let mut registry = unserved_registry(&root)?;
        registry.common_directory = std::fs::canonicalize(root.join(".git"))?;
        let registry = Arc::new(registry);
        let held = crate::election::claim(&root)?;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        let refusal = registry
            .workspace_for(&root, |_| ())
            .await
            .map(drop)
            .expect_err("a held election refuses the build");
        drop(recorder);

        assert_eq!(
            refusal,
            (
                axum::http::StatusCode::CONFLICT,
                "workspace already has a serving process"
            )
        );
        let answer = registry.refusal_response(refusal).await;
        assert_eq!(answer.status(), axum::http::StatusCode::CONFLICT);
        assert_eq!(
            crate::http::WorkspaceRefusal::named_by(answer.headers()),
            Some(crate::http::WorkspaceRefusal::Held),
            "a client classifies the refusal by its header"
        );
        assert!(
            !registry.workspaces.lock().await.contains_key(&root),
            "a refused build leaves no workspace registered"
        );
        let records = drain.queued_records();
        let refused = records
            .iter()
            .find(|record| record.message() == "repository workspace build refused")
            .ok_or("the refused build is recorded")?;
        assert_eq!(refused.level(), "warn");
        let fields: serde_json::Value = serde_json::from_str(refused.fields())?;
        assert_eq!(
            fields["refusal"], "workspace already has a serving process",
            "{fields}"
        );
        drop(held);
        Ok(())
    }

    /// A client beside the server of a folder that became part of the repository is told that
    /// this server leaves by itself, and what to do when it does not.
    #[tokio::test]
    async fn a_held_worktree_index_names_the_server_of_the_folder_before_git_init()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let mut registry = unserved_registry(&root)?;
        registry.common_directory = std::fs::canonicalize(root.join(".git"))?;
        let registry = Arc::new(registry);
        let _folder_server = crate::election::claim(&root)?;

        let refusal = registry
            .workspace_for(&root, |_| ())
            .await
            .map(drop)
            .expect_err("the folder's server holds the index");
        let answer = registry.refusal_response(refusal).await;
        let body = axum::body::to_bytes(answer.into_body(), 4096).await?;
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(body["refusal"], "held", "{body}");
        assert_eq!(
            body["detail"],
            "another process holds this worktree's index; a rift server started before this \
             folder became part of the repository may still serve it and leaves within \
             seconds: retry, and if this repeats, run `rift server stop` in this folder or end \
             that process"
        );
        Ok(())
    }

    /// A workspace whose first request ends while the workspace opens is opened all the
    /// same, and the next request finds it open.
    #[tokio::test]
    async fn an_opening_goes_on_after_the_request_that_asked_for_it_ends()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = committed_workspace(directory.path())?;
        let mut registry = unserved_registry(&root)?;
        registry.common_directory = std::fs::canonicalize(root.join(".git"))?;
        let registry = Arc::new(registry);
        let gate = registry.build_gate.lock().await;
        {
            let mut request = std::pin::pin!(registry.workspace_for(&root, |_| ()));
            let deadline = tokio::time::Instant::now() + STEP_MAX;
            while !registry.workspaces.lock().await.contains_key(&root) {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the request never registered its workspace"
                );
                tokio::select! {
                    biased;
                    _ = request.as_mut() => return Err("the opening waits at the gate".into()),
                    () = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
            }
        }
        drop(gate);

        let cell = registry
            .workspaces
            .lock()
            .await
            .get(&root)
            .cloned()
            .ok_or("the opening keeps its workspace registered")?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while cell.get().is_none() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the opening ended with its request"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let ((), activity) = registry
            .workspace_for(&root, |_| ())
            .await
            .map_err(|error| format!("{error:?}"))?;
        drop(activity);
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// The first call crosses the proxy while a build gate holds the new worktree. Its
    /// refusal keeps the connection, and preparation finishes without another read.
    #[tokio::test]
    async fn an_opening_refusal_crosses_the_proxy_and_starts_the_index()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (_directory, _linked_parent, main, linked) =
            main_and_edited_linked_worktree().map_err(|error| error.to_string())?;
        // The configuration watch reads this file again on its first turn.
        let mut configuration = std::fs::read_to_string(main.join("rift.toml"))?;
        configuration.push_str("\n[server]\ntimeouts.index = \"1s\"\n");
        std::fs::write(main.join("rift.toml"), configuration)?;
        let server = repository_server(&main)
            .await
            .map_err(|error| error.to_string())?;
        let _election = publish_repository_fixture(&server, &main)?;
        let upstream =
            crate::proxy::connect_serving_for_test(&main, server.product_identity()).await?;
        let (client, connection) = crate::proxy::proxied_client(
            &main,
            server.product_identity().clone(),
            upstream,
            vec![],
        )
        .await?;
        let registry = server
            .repository_workspaces
            .as_ref()
            .ok_or("workspace registry")?;
        let gate = registry.build_gate.lock().await;
        let request = || {
            CallToolRequestParams::new("symbols").with_arguments(
                serde_json::json!({"symbol": "rift://symbol/rust/workspace_fixture#cedar",
                    "context": "worktree=linked"})
                .as_object()
                .cloned()
                .expect("tool arguments"),
            )
        };
        let answer = tokio::time::timeout(STEP_MAX, client.peer().call_tool(request())).await?;
        let rmcp::ServiceError::McpError(refusal) = answer.expect_err("opening is held") else {
            return Err("the proxy must return the preparation refusal".into());
        };
        let data: rift_protocol::error::ErrorData =
            serde_json::from_value(refusal.data.ok_or("typed refusal")?)?;
        assert_eq!(
            data.code,
            rift_protocol::error::ErrorCode::TemporarilyUnavailable
        );
        assert_eq!(
            data.retry,
            rift_protocol::error::RetryDirective::SameRequest
        );
        assert!(
            data.message.contains("workspace preparation"),
            "{}",
            data.message
        );
        // A sibling on this same connection still answers while the new workspace waits.
        tokio::time::timeout(STEP_MAX, client.peer().list_tools(None)).await??;
        let cell = registry
            .workspaces
            .lock()
            .await
            .get(&linked)
            .cloned()
            .ok_or("opening retained")?;
        assert!(cell.get().is_none(), "the build gate is still held");
        // Jobs retain their own wait, even after the MCP request has refused.
        let mut job_request = axum::extract::Request::builder()
            .header(WORKSPACE_ROOT_HEADER, linked.to_str().ok_or("UTF-8 root")?)
            .body(axum::body::Body::empty())?;
        let mut job = Box::pin(registry.requested_workspace(&mut job_request, |_| ()));
        assert!(
            tokio::time::timeout(Duration::from_secs(2), job.as_mut())
                .await
                .is_err()
        );
        drop(gate);
        tokio::time::timeout(Duration::from_secs(30), job)
            .await?
            .map_err(|error| format!("{error:?}"))?;
        let workspace = cell.get().ok_or("opening finished")?;
        // indexed() only waits. It cannot start the supervisor on behalf of this test.
        tokio::time::timeout(Duration::from_secs(30), workspace.server.indexed()).await?;
        let answer = tokio::time::timeout(STEP_MAX, client.peer().call_tool(request())).await??;
        assert_ne!(answer.is_error, Some(true), "{answer:?}");
        client.cancel().await?;
        connection.await??;
        server.stop.cancel();
        server.stopped(Duration::from_secs(10)).await.1?;
        Ok(())
    }

    /// Builds the workspace at each of `roots` in `registry`, in order.
    async fn built_cells(
        registry: &super::RepositoryWorkspaceRegistry,
        roots: &[&Path],
    ) -> Result<
        Vec<Arc<tokio::sync::OnceCell<super::RepositoryWorkspace>>>,
        Box<dyn std::error::Error>,
    > {
        let mut cells = Vec::new();
        for root in roots {
            let cell = registry
                .workspace_cell(root, asked())
                .await
                .map_err(|error| format!("{error:?}"))?;
            cell.get_or_try_init(|| registry.build_workspace(root.to_path_buf()))
                .await
                .map_err(|error| format!("{error:?}"))?;
            cells.push(cell);
        }
        Ok(cells)
    }

    /// Main occupies the only place even with no read in progress (#2072).
    #[tokio::test]
    async fn one_workspace_names_the_place_retained_by_main()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = committed_workspace(directory.path())?;
        let registry = unserved_registry_of(&main, 1)?;
        let cells = built_cells(&registry, &[&main]).await?;
        assert_eq!(
            cells[0]
                .get()
                .ok_or("main is built")?
                .activity
                .active_requests(),
            0,
        );
        let background = super::Admission::Background {
            activity: u64::MAX,
            deadline: super::Instant::now() + STEP_MAX,
        };
        let refusal = registry
            .workspace_cell(&main.join("linked"), background)
            .await
            .map(drop)
            .expect_err("a background build takes no place from main");
        assert_eq!(refusal, super::WORKSPACE_NOT_OLDER);
        let refusal = registry
            .workspace_cell(&main.join("linked"), asked())
            .await
            .map(drop)
            .expect_err("main retains the only place");
        let answer = registry.refusal_response(refusal).await;
        let refusal = crate::http::WorkspaceRefusal::named_by(answer.headers())
            .ok_or("typed workspace refusal")?;
        assert_eq!(refusal, crate::http::WorkspaceRefusal::MainOnly);
        assert_eq!(
            refusal.remedy(),
            "the worktree supplying the server settings takes the only place allowed by server.workspaces = 1; set server.workspaces to at least 2 to read another worktree"
        );
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// A linked worktree can take the free place before main, so main retries (#2072).
    #[tokio::test]
    async fn one_workspace_keeps_the_retry_when_a_linked_worktree_is_reading()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let registry = unserved_registry_of(&main, 1)?;
        let cells = built_cells(&registry, &[&linked]).await?;
        let read = cells[0].get().ok_or("linked is built")?.activity.begin();
        let refusal = registry
            .workspace_cell(&main, asked())
            .await
            .map(drop)
            .expect_err("linked has a read in progress");
        assert_eq!(refusal, super::WORKSPACE_LIMIT);
        drop(read);
        registry
            .workspace_cell(&main, asked())
            .await
            .map_err(|error| format!("{error:?}"))?;
        assert!(registry.workspaces.lock().await.contains_key(&main));
        let response = registry.refusal_response(refusal).await;
        assert_eq!(
            crate::http::WorkspaceRefusal::named_by(response.headers()),
            Some(crate::http::WorkspaceRefusal::Limit { limit: 1, held: 1 })
        );
        assert!(registry.workspace_cell(&main, asked()).await.is_ok());
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_bare_repository_names_the_worktree_supplying_settings()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _linked_parent, main, _linked) = main_and_linked_worktree()?;
        let parent = tempfile::tempdir()?;
        let bare = parent.path().join("bare");
        rift_history::fixture::git(
            &main,
            &[
                "clone",
                "--bare",
                main.to_str().ok_or("main path")?,
                bare.to_str().ok_or("bare path")?,
            ],
        );
        let linked_parent = tempfile::tempdir()?;
        let linked = add_linked_worktree(&bare, linked_parent.path())?;
        let serving =
            crate::repository::repository_serving(&linked).ok_or("repository selection")?;
        assert_eq!(serving.authority_root, linked);
        let registry = unserved_registry_of(&linked, 1)?;
        let _cells = built_cells(&registry, &[&linked]).await?;
        let refusal = registry
            .workspace_cell(&linked.join("other"), asked())
            .await
            .map(drop)
            .expect_err("settings worktree stays");
        assert_eq!(refusal, super::WORKSPACE_MAIN_ONLY);
        let response = registry.refusal_response(refusal).await;
        let refusal =
            crate::http::WorkspaceRefusal::named_by(response.headers()).ok_or("typed refusal")?;
        assert_eq!(
            refusal.remedy(),
            "the worktree supplying the server settings takes the only place allowed by server.workspaces = 1; set server.workspaces to at least 2 to read another worktree"
        );
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// With every place taken, a newer worktree makes the oldest read one leave; the main
    /// worktree stays, and so does a worktree with a read in progress.
    #[tokio::test]
    async fn a_newer_worktree_makes_the_oldest_one_leave() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let mut roots = Vec::new();
        for name in ["a-main", "b-old", "c-new", "d-newest"] {
            let root = directory.path().join(name);
            std::fs::create_dir_all(&root)?;
            roots.push(committed_workspace(&root)?);
        }
        let registry = unserved_registry_of(&roots[0], 3)?;
        let cells = built_cells(&registry, &[&roots[0], &roots[1], &roots[2]]).await?;

        // The read of the older worktree ended before the read of the newer one.
        let old = cells[1].get().ok_or("old is built")?;
        drop(old.activity.begin());
        tokio::time::sleep(Duration::from_millis(20)).await;
        let new = cells[2].get().ok_or("new is built")?;
        drop(new.activity.begin());
        registry
            .workspace_cell(&roots[3], asked())
            .await
            .map_err(|error| format!("{error:?}"))?;
        {
            let held = registry.workspaces.lock().await;
            assert!(held.contains_key(&roots[0]), "the main worktree stays");
            assert!(!held.contains_key(&roots[1]), "the oldest leaves");
            assert!(held.contains_key(&roots[2]), "the newer stays");
            assert!(held.contains_key(&roots[3]), "the asked worktree is placed");
        }

        // A worktree with a read in progress stays: here every other one is read.
        let cells = built_cells(&registry, &[&roots[3]]).await?;
        let _reads = [
            cells[0].get().ok_or("newest is built")?.activity.begin(),
            new.activity.begin(),
        ];
        let refusal = registry
            .workspace_cell(&roots[1], asked())
            .await
            .map(drop)
            .expect_err("no worktree can leave");
        assert_eq!(refusal, super::WORKSPACE_LIMIT);
        let answer = registry.refusal_response(refusal).await;
        assert_eq!(answer.status(), axum::http::StatusCode::CONFLICT);
        assert_eq!(
            crate::http::WorkspaceRefusal::named_by(answer.headers()),
            Some(crate::http::WorkspaceRefusal::Limit { limit: 3, held: 3 }),
            "a client reads the limit and the held count"
        );
        let body = axum::body::to_bytes(answer.into_body(), 4096).await?;
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(body["refusal"], "limit", "{body}");
        assert_eq!(
            (body["limit"].as_u64(), body["held"].as_u64()),
            (Some(3), Some(3))
        );
        Ok(())
    }

    /// A stop for a newer worktree that fails is completed by the next release pass: the place
    /// frees, the worktree is stored as left, and a read opens it again. Until then no second
    /// worktree leaves. A task that never finishes is parked where the supervisor's own task
    /// runs, so the first stop misses its deadline.
    #[tokio::test]
    async fn a_failed_stop_for_a_newer_worktree_is_completed_by_the_next_pass()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::index_management::{WorktreeState, worktree_states};
        let (_main_dir, _parent, main, linked, mut registry) =
            registry_of_linked(&["agent-a", "codex-1"])?;
        registry.common_directory = std::fs::canonicalize(main.join(".git"))?;
        let registry = Arc::new(registry);
        let cells = built_cells(&registry, &[&main, &linked[0], &linked[1]]).await?;
        for wanted in crate::worktree_indexing::wanted(&main, 3)? {
            wanted.measured()?.store_indexed((1, 1))?;
        }
        store_activity(&main, &linked[0], 5_000)?;
        store_activity(&main, &linked[1], 9_000)?;
        let oldest = cells[1].get().ok_or("the oldest is built")?;
        oldest.server.supervise().await;
        let validation = &oldest.supervisor.validation;
        let stuck = tokio::spawn(std::future::pending::<()>());
        let supervisor_task = validation.task.lock().await.replace(stuck);
        let supervisor_task = supervisor_task.ok_or("the built workspace runs its supervisor")?;
        validation.cancellation.cancel();
        tokio::time::timeout(STEP_MAX, supervisor_task).await??;
        let extra = tempfile::tempdir()?;
        let newest = extra.path().join("newest");

        let refused = registry.workspace_cell(&newest, asked()).await.map(drop);
        let unavailable = axum::http::StatusCode::SERVICE_UNAVAILABLE;
        assert_eq!(refused, Err((unavailable, "workspace is stopping")));
        assert!(
            registry.workspaces.lock().await.contains_key(&linked[0]),
            "the worktree whose stop failed keeps its place"
        );

        let at_once = super::Admission::Read {
            deadline: super::Instant::now(),
        };
        let refused = registry.workspace_cell(&newest, at_once).await.map(drop);
        assert!(
            registry.workspaces.lock().await.contains_key(&linked[1]),
            "no second worktree leaves while the first one stops"
        );
        assert_eq!(
            refused,
            Err((unavailable, "repository admission timed out"))
        );

        registry.evict_released().await;
        {
            let held = registry.workspaces.lock().await;
            assert!(!held.contains_key(&linked[0]), "the pass frees the place");
            assert!(held.contains_key(&linked[1]), "the other worktree stays");
        }
        let states = worktree_states(&main)?;
        let state = |root: &Path| {
            let entry = states.iter().find(|entry| entry.root == root);
            entry.map(|entry| entry.state.clone())
        };
        assert_eq!(state(&linked[0]), Some(WorktreeState::NotIndexed));
        assert!(matches!(
            state(&linked[1]),
            Some(WorktreeState::Indexed { .. })
        ));

        drop(cells);
        let read = async {
            loop {
                let opened = registry
                    .workspace_for(&linked[0], |workspace| workspace.server.clone())
                    .await;
                // A metrics database that outlasted its close holds the lease until it ends.
                if !matches!(opened, Err(refusal) if refusal == super::WORKSPACE_HELD) {
                    break opened;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let (server, _reading) = tokio::time::timeout(STEP_MAX, read)
            .await?
            .map_err(|error| format!("{error:?}"))?;
        server.supervise().await;
        let (_, counts) = tokio::time::timeout(STEP_MAX, server.indexed()).await?;
        assert!(counts.symbols > 0, "the worktree answers from its index");
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// The folders, main root, linked roots, and registry of [`registry_of_linked`].
    type LinkedRegistry = (
        tempfile::TempDir,
        tempfile::TempDir,
        std::path::PathBuf,
        Vec<std::path::PathBuf>,
        super::RepositoryWorkspaceRegistry,
    );

    /// A committed main worktree and `count` linked worktrees of it, built, with the
    /// registry that holds them all (limit `count + 1`).
    fn registry_of_linked(names: &[&str]) -> Result<LinkedRegistry, Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let parent = tempfile::tempdir()?;
        let main = committed_workspace(directory.path())?;
        let mut linked = Vec::new();
        for name in names {
            let path = parent.path().join(name);
            rift_history::fixture::git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    path.to_str().ok_or("temporary path is UTF-8")?,
                    "HEAD",
                ],
            );
            let path = std::fs::canonicalize(path)?;
            crate::server::hermetic_workspace(&path, "")?;
            linked.push(path);
        }
        let registry = unserved_registry_of(&main, 3)?;
        Ok((directory, parent, main, linked, registry))
    }

    fn store_activity(
        main: &Path,
        root: &Path,
        activity: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let entry = crate::index_management::worktree_states(main)?
            .into_iter()
            .find(|entry| entry.root == root)
            .ok_or("the worktree is listed")?;
        crate::index_management::set_worktree_activity(
            main,
            (entry.name.as_deref(), entry.created),
            activity,
        )?;
        Ok(())
    }

    /// The oldest worktree is chosen by the stored activity (creation, `HEAD` moves) and
    /// the reads together, not by the order the reads ended.
    #[tokio::test]
    async fn a_head_move_keeps_a_worktree_the_reads_alone_would_release()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_dir, _parent, main, linked, registry) =
            registry_of_linked(&["agent-a", "codex-1"])?;
        let cells = built_cells(&registry, &[&main, &linked[0], &linked[1]]).await?;
        // agent-a was read first, codex-1 last; agent-a's HEAD moved after both reads.
        drop(cells[1].get().ok_or("built")?.activity.begin());
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(cells[2].get().ok_or("built")?.activity.begin());
        let future = crate::index_management::unix_millis(std::time::SystemTime::now()) + 60_000;
        store_activity(&main, &linked[0], future)?;
        let extra = tempfile::tempdir()?;
        let newest = extra.path().join("newest");
        registry
            .workspace_cell(&newest, asked())
            .await
            .map(drop)
            .map_err(|error| format!("{error:?}"))?;
        let held = registry.workspaces.lock().await;
        assert!(held.contains_key(&linked[0]), "the HEAD move keeps agent-a");
        assert!(!held.contains_key(&linked[1]), "codex-1 leaves");
        Ok(())
    }

    #[tokio::test]
    async fn pressure_keeps_main_and_active_worktrees_and_releases_the_oldest_idle_one()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, _parent, main, linked, mut registry) =
            registry_of_linked(&["agent-a", "codex-1"])?;
        registry.common_directory =
            crate::repository::discover_common_directory(&main).ok_or("repository")?;
        let registry = Arc::new(registry);
        for root in [&main, &linked[0], &linked[1]] {
            let (_, activity) = registry.server_for(root).await?.ok_or("opened")?;
            drop(activity);
        }
        let future = crate::index_management::unix_millis(std::time::SystemTime::now()) + 60_000;
        store_activity(&main, &linked[0], future)?;
        assert!(registry.release_for_memory().await);
        {
            let places = registry.workspaces.lock().await;
            assert!(
                places.contains_key(&linked[0]),
                "recent activity keeps the first worktree"
            );
            assert!(
                !places.contains_key(&linked[1]),
                "the oldest idle worktree leaves first"
            );
        }
        let (_, active) = registry.server_for(&linked[1]).await?.ok_or("active")?;
        let budget = Arc::new(crate::memory::MemoryBudget::new(100).with_usage(|| 0));
        budget.repository(&registry);
        let held = budget.admit(80, false).await?;
        let next = budget.admit(30, true).await?;
        assert!(budget.under_pressure());
        assert!(!registry.release_for_memory().await);
        {
            let places = registry.workspaces.lock().await;
            assert!(places.contains_key(&main));
            assert!(places.contains_key(&linked[1]));
            assert!(!places.contains_key(&linked[0]));
        }
        drop((held, next, active));
        assert!(registry.release_for_memory().await);
        registry
            .shutdown(tokio::time::Instant::now() + STEP_MAX)
            .await?;
        Ok(())
    }

    /// The status of a worktree whose stored state matches it is read once for each activity:
    /// a look after another worktree's build passes over it, and a `HEAD` move has it read
    /// again.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_current_worktree_is_read_once_for_each_activity()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_dir, _parent, main, linked, registry) = registry_of_linked(&["agent-a"])?;
        for wanted in crate::worktree_indexing::wanted(&main, 3)? {
            wanted.measured()?.store_indexed((1, 1))?;
        }
        let mut tried = std::collections::BTreeMap::new();
        assert!(registry.next_unindexed(&mut tried).await?.is_none());
        assert_eq!(
            tried.keys().collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from([&main, &linked[0]]),
            "both worktrees match their stored state"
        );
        assert_eq!(
            registry.indexed_places().await,
            std::collections::BTreeSet::from([main.clone(), linked[0].clone()])
        );

        // A look that read this status again would answer the worktree.
        std::fs::write(linked[0].join("lib.rs"), "pub fn cedar() {}\n")?;
        assert!(registry.next_unindexed(&mut tried).await?.is_none());

        let moved = crate::index_management::unix_millis(std::time::SystemTime::now()) + 60_000;
        store_activity(&main, &linked[0], moved)?;
        let next = registry
            .next_unindexed(&mut tried)
            .await?
            .ok_or("the moved worktree is read again")?;
        assert_eq!(next.root(), linked[0]);
        Ok(())
    }

    /// A record the disk refuses to read keeps no worktree from its build.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_record_stops_no_build() -> Result<(), Box<dyn std::error::Error>> {
        let (_main_dir, _parent, main, linked, registry) =
            registry_of_linked(&["agent-a", "codex-1"])?;
        let records = main.join(".git/.rift/worktree-state");
        std::fs::create_dir_all(&records)?;
        let refused = records.join("linked-agent-a.json");
        // A link to itself refuses every open, whoever runs the test.
        std::os::unix::fs::symlink(&refused, &refused)?;
        let mut tried = std::collections::BTreeMap::new();
        let mut planned = std::collections::BTreeSet::new();
        while let Some(next) = registry.next_unindexed(&mut tried).await? {
            tried.insert(next.root().to_path_buf(), next.activity());
            assert!(planned.insert(next.root().to_path_buf()));
        }
        assert_eq!(
            planned,
            std::collections::BTreeSet::from([main.clone(), linked[0].clone(), linked[1].clone()])
        );
        Ok(())
    }

    /// A worktree whose Git index is damaged keeps no other worktree from its build.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_worktree_without_a_status_stops_no_build() -> Result<(), Box<dyn std::error::Error>>
    {
        let (_main_dir, _parent, main, linked, registry) =
            registry_of_linked(&["agent-a", "codex-1"])?;
        for wanted in crate::worktree_indexing::wanted(&main, 3)? {
            if wanted.root() != linked[1] {
                wanted.measured()?.store_indexed((1, 1))?;
            }
        }
        std::fs::write(main.join(".git/worktrees/agent-a/index"), "damaged")?;
        let mut unread = crate::worktree_indexing::wanted(&main, 3)?
            .into_iter()
            .filter(|wanted| wanted.root() == linked[0]);
        let unread = unread.next().ok_or("the worktree is wanted")?;
        assert!(unread.is_current().is_err());
        assert!(unread.measured().is_err());
        let mut tried = std::collections::BTreeMap::new();
        let mut planned = std::collections::BTreeSet::new();
        while let Some(next) = registry.next_unindexed(&mut tried).await? {
            tried.insert(next.root().to_path_buf(), next.activity());
            assert!(planned.insert(next.root().to_path_buf()));
        }
        assert_eq!(
            planned,
            std::collections::BTreeSet::from([linked[0].clone(), linked[1].clone()])
        );
        Ok(())
    }

    /// A root that is not a member of the served repository gets no cell from the
    /// background build, and its stored state stays not indexed.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_worktree_of_another_repository_is_not_indexed_in_the_background()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::index_management::WorktreeState;
        let (_main_dir, _parent, main, linked, mut registry) = registry_of_linked(&["agent-a"])?;
        registry.common_directory = std::fs::canonicalize(main.join(".git"))?;
        let wanted = crate::worktree_indexing::wanted(&main, 3)?
            .into_iter()
            .find(|wanted| wanted.root() == linked[0])
            .ok_or("the linked worktree is wanted")?;
        let other = tempfile::tempdir()?;
        rift_history::fixture::init(other.path());
        std::fs::write(other.path().join("lib.rs"), "pub fn other() {}\n")?;
        rift_history::fixture::commit_all(other.path(), "other");
        std::fs::write(
            linked[0].join(".git"),
            format!("gitdir: {}\n", other.path().join(".git").display()),
        )?;

        registry
            .index_in_background(&wanted)
            .await
            .map_err(|error| format!("{error:?}"))?;

        assert!(!registry.workspaces.lock().await.contains_key(&linked[0]));
        let state = crate::index_management::worktree_states(&main)?
            .into_iter()
            .find(|entry| entry.root == linked[0]);
        assert!(state.is_none_or(|entry| entry.state == WorktreeState::NotIndexed));
        Ok(())
    }

    /// A held worktree that is still initializing is no reason to refuse: the request
    /// waits for it, and takes the place of the oldest once it is built.
    #[tokio::test]
    async fn an_initializing_worktree_is_waited_for_not_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_dir, _parent, main, linked, registry) =
            registry_of_linked(&["agent-a", "codex-1"])?;
        let registry = Arc::new(registry);
        let cells = built_cells(&registry, &[&main]).await?;
        drop(cells);
        let initializing = registry
            .workspace_cell(&linked[0], asked())
            .await
            .map_err(|error| format!("{error:?}"))?;
        let other = registry
            .workspace_cell(&linked[1], asked())
            .await
            .map_err(|error| format!("{error:?}"))?;
        assert!(initializing.get().is_none() && other.get().is_none());
        let extra = tempfile::tempdir()?;
        let newest = extra.path().join("newest");
        let waiting = {
            let registry = Arc::clone(&registry);
            let newest = newest.clone();
            tokio::spawn(async move { registry.workspace_cell(&newest, asked()).await.map(drop) })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished(), "waits while the places initialize");
        for (root, cell) in [(&linked[0], &initializing), (&linked[1], &other)] {
            cell.get_or_try_init(|| registry.build_workspace(root.clone()))
                .await
                .map_err(|error| format!("{error:?}"))?;
        }
        waiting.await?.map_err(|error| format!("{error:?}"))?;
        assert!(registry.workspaces.lock().await.contains_key(&newest));
        Ok(())
    }

    /// A background build replaces a worktree older than its own activity, and finds no
    /// place when every held one is newer or has a read in progress.
    #[tokio::test]
    async fn a_background_build_replaces_only_an_older_worktree()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_dir, _parent, main, linked, registry) =
            registry_of_linked(&["agent-a", "codex-1"])?;
        built_cells(&registry, &[&main, &linked[0], &linked[1]]).await?;
        store_activity(&main, &linked[0], 5_000)?;
        store_activity(&main, &linked[1], 9_000)?;
        let extra = tempfile::tempdir()?;
        let newest = extra.path().join("newest");
        let background = |activity| super::Admission::Background {
            activity,
            deadline: super::Instant::now() + Duration::from_secs(30),
        };
        let refusal = registry
            .workspace_cell(&newest, background(4_000))
            .await
            .map(drop)
            .expect_err("every held worktree is newer");
        assert_eq!(refusal, super::WORKSPACE_NOT_OLDER);
        registry
            .workspace_cell(&newest, background(7_000))
            .await
            .map(drop)
            .map_err(|error| format!("{error:?}"))?;
        let held = registry.workspaces.lock().await;
        assert!(!held.contains_key(&linked[0]), "the older one leaves");
        assert!(held.contains_key(&linked[1]), "the newer one stays");
        Ok(())
    }

    /// #2066: opening storage early must leave a sole workspace place for a linked client.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn initial_storage_leaves_a_single_place_for_a_linked_worktree()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_main_directory, _linked_parent, main, linked) = main_and_linked_worktree()?;
        let mut registry = unserved_registry_of(&main, 1)?;
        registry.common_directory = rift_history::Repository::open(&main)?
            .common_directory()
            .to_path_buf();
        for wanted in crate::worktree_indexing::wanted(&main, 1)? {
            wanted.measured()?.store_indexed((1, 1))?;
        }
        assert!(super::initial_storage_root(&registry).is_none());
        let registry = Arc::new(registry);
        super::start_background_indexing(&registry, super::BackgroundIndexing::On);
        registry
            .workspace_for(&linked, |_| ())
            .await
            .map_err(|error| format!("{error:?}"))?;
        let held = registry.workspaces.lock().await;
        assert!(held.contains_key(&linked));
        assert!(!held.contains_key(&main));
        drop(held);
        registry.stop.cancel();
        registry
            .shutdown(tokio::time::Instant::now() + Duration::from_secs(10))
            .await?;
        Ok(())
    }
}
