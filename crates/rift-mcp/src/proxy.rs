//! Stateless stdio proxy to the workspace's elected rift server.
//!
//! `rift mcp` serves agents over stdio while the workspace's state lives in
//! one `rift server` process. Every request forwards to that server: the
//! proxy adopts a recorded server when the lock document names a live one,
//! starts a detached server when the workspace has none, and reconnects -
//! single-flight, one retry per read - when the server it held goes
//! away, so an agent session survives server restarts.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderName, HeaderValue};
use rift_core::CapturedStream;
use rift_error::{RiftError, errors};
use rift_protocol::configuration::ServerConfiguration;
use rift_protocol::error as wire;
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::lock::{ProductIdentity, ServerLock};
use rmcp::handler::server::tool::IntoCallToolResult as _;
use rmcp::model::CallToolRequest;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CancelledNotificationParam, ClientRequest, Extensions,
    GetExtensions as _, GetMeta as _, Implementation, ListResourceTemplatesRequest,
    ListResourceTemplatesRequestMethod, ListResourceTemplatesResult, ListResourcesRequest,
    ListResourcesRequestMethod, ListResourcesResult, ListToolsRequest, ListToolsRequestMethod,
    ListToolsResult, PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams,
    ReadResourceResponse, ServerCapabilities, ServerConfig, ServerPeerInfo, ServerResult,
    SubscriptionFilter,
};
use rmcp::service::{
    Peer, PeerRequestOptions, QuitReason, RequestContext, RoleClient, RoleServer, RunningService,
    SubscriptionContext,
};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt as _, ErrorData, ServerHandler, ServiceError,
    ServiceExt as _,
};
use semver::Version;

use crate::checkout_watch::{CheckoutWatch, ListenStreams};
#[cfg(test)]
use crate::election::probe;
use crate::election::{ElectionObservation, ServerPresence, StaleReason, observe, presence_field};
use crate::failure::{McpErrorExt as _, WireFailure as _};
use crate::http::{MCP_PATH, StopRequestFailure, WORKSPACE_ROOT_HEADER, request_stop};
use crate::identity::BuildCheckout;
use crate::metrics::{
    Ending, MCP_CLIENT_OPERATION_DURATION, McpRequest, RESOURCE_TEMPLATES_LIST, RESOURCES_LIST,
    RESOURCES_READ, SKILLS_GET, SKILLS_LIST, TOOLS_LIST,
};
use crate::output::OutputPolicy;
use crate::repository::serving_state_directory;
use crate::spawn::{
    ClientExecutable, PRESENCE_POLL_INTERVAL, START_POLL_ATTEMPT_COUNT, START_WAIT_MAX,
    SpawnPollOutcome, StartSpawns, StartupCapture,
};
#[cfg(test)]
use crate::validation::ConfigurationState;

mod candidates;
mod change;
mod identity;
pub(crate) use identity::backend_owner;
mod package;
mod query;
pub(crate) use candidates::normalized_params;
mod http_client;
pub(crate) use http_client::workspace_limit_error;
mod projects;
mod source;
pub(crate) use candidates::captured_expiry;
use http_client::WorktreeRoute;
pub(crate) use http_client::encode_bounded;

/// Bound on one upstream connect-and-initialize attempt.
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Allowance past the server's own request bounds for its answer to be
/// rendered and to travel back to the proxy.
const FORWARD_ANSWER_GRACE: Duration = Duration::from_secs(10);

/// The most sends of one forwarded request: one that meets a server already gone, one that a
/// server takes and ends on, and one more.
const FORWARD_SENDS_MAX: u32 = 3;

tokio::task_local! {
    /// The worktree the context of the `tools/call` being served names: every request the
    /// call forwards through the proxy that resolved it reads that worktree.
    static CALL_ROUTE: CallRoute;
}

/// The root one `tools/call` reads, and the root of the proxy that forwards it there:
/// the primary project for a worktree, the profile's backend for a profile, and none for
/// a profile the starting checkout does not serve, which the call's backend refuses.
#[derive(Clone, Debug)]
struct CallRoute {
    forwarded_by: Option<Arc<Path>>,
    route: WorktreeRoute,
    projects: ProjectRoutes,
    checkouts: crate::context::ListedCheckouts,
}

/// The projects and profiles of the repository a call reads, each by the root of the proxy
/// that forwards to it: the route to its folder in the worktree the call names, or why that
/// worktree has none. One that is read from its own root is not among them, as is a project of
/// another repository.
type ProjectRoutes = Vec<(Arc<Path>, Result<WorktreeRoute, RiftError>)>;

/// A project or profile, to be found in the worktree a call names.
struct RegisteredFolder {
    /// The root of the proxy that forwards to it.
    root: Arc<Path>,
    /// The root of the project, which is the served one for a profile of that.
    project: Arc<Path>,
    profile: Option<String>,
}

/// The listing the route of this call already read. No listing survives into the next call.
fn call_checkouts() -> crate::context::ListedCheckouts {
    CALL_ROUTE
        .try_with(|call| call.checkouts.clone())
        .unwrap_or_default()
}

impl CallRoute {
    /// The route of the proxy at `root`; `None` when it reads its own root.
    ///
    /// # Errors
    /// Returns why the worktree the call names has no folder for that proxy.
    fn of(&self, root: &Arc<Path>) -> Result<Option<WorktreeRoute>, RiftError> {
        if self.forwarded_by.as_ref() == Some(root) {
            return Ok(Some(self.route.clone()));
        }
        self.projects
            .iter()
            .find(|(project, _)| project == root)
            .map(|(_, route)| route.clone())
            .transpose()
    }
}

/// The experimental capability under which Codex sends its sandbox state, with its working
/// folder as `sandboxCwd`, in the `_meta` of every `tools/call`.
const CODEX_SANDBOX_STATE: &str = "codex/sandbox-state-meta";
/// The `_meta` entry of every Codex `tools/call` whose `workspaces` map holds the working
/// folder as its only key.
const CODEX_TURN_METADATA: &str = "x-codex-turn-metadata";

/// `capabilities` with the experimental capability under which Codex sends its working
/// folder on every `tools/call`, which [`client_working_folder`] reads.
fn with_codex_working_folder(mut capabilities: ServerCapabilities) -> ServerCapabilities {
    capabilities
        .experimental
        .get_or_insert_default()
        .insert(CODEX_SANDBOX_STATE.to_owned(), serde_json::Map::new());
    capabilities
}

/// The working folder a Codex client sends in the `_meta` of a `tools/call`, as it was
/// typed: `sandboxCwd` of its sandbox state, a `file://` URI, or else the only key of the
/// `workspaces` of its turn metadata, a plain path.
fn client_working_folder(meta: &serde_json::Map<String, serde_json::Value>) -> Option<PathBuf> {
    meta.get(CODEX_SANDBOX_STATE)
        .and_then(|state| state.get("sandboxCwd"))
        .and_then(serde_json::Value::as_str)
        .and_then(|uri| reqwest::Url::parse(uri).ok())
        .filter(|uri| uri.scheme() == "file")
        .and_then(|uri| uri.to_file_path().ok())
        .or_else(|| {
            let workspaces = meta
                .get(CODEX_TURN_METADATA)?
                .get("workspaces")?
                .as_object()?;
            match workspaces.keys().collect::<Vec<_>>().as_slice() {
                [only] => Some(PathBuf::from(only)),
                _ => None,
            }
        })
}

/// The route to the root `context` names for the project at `start`: the root of its profile
/// inside the worktree it names, or the project's folder there, with the name of the
/// profile.
///
/// # Errors
/// Returns the refusal of [`crate::context::resolve_context`], such as
/// `context_worktree_unknown` with one row per worktree, or `forward_failed` for a root a
/// header cannot carry.
async fn context_route(
    start: &Path,
    context: rift_protocol::context::ReadContext,
) -> Result<(WorktreeRoute, Option<String>), RiftError> {
    let defer_revision = context.revision().is_some();
    context_routes(start, context, Vec::new(), defer_revision)
        .await
        .map(|(call, profile)| (call.route, profile))
}

/// Whether `error` says that a worktree does not have a project or profile.
fn names_absence(error: &RiftError) -> bool {
    [
        errors::server::context_project_folder_missing::SLUG,
        errors::server::context_profile_unknown::SLUG,
    ]
    .contains(&error.slug())
}

/// The route of [`context_route`], with the route to each of `registered` in the worktree
/// `context` names. Under a commit, one that this worktree does not have reads the commit from
/// its registered folder.
///
/// # Errors
/// Returns the refusal of [`context_route`].
async fn context_routes(
    start: &Path,
    context: rift_protocol::context::ReadContext,
    registered: Vec<RegisteredFolder>,
    defer_revision: bool,
) -> Result<(CallRoute, Option<String>), RiftError> {
    let start = start.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let resolved = crate::context::route_context(&start, &context, defer_revision)?;
        let (route, profile) = match resolved.profile() {
            Some(profile) => (
                WorktreeRoute::for_root(&profile.root)?,
                Some(profile.name.clone()),
            ),
            None => (WorktreeRoute::for_root(resolved.folder())?, None),
        };
        let commit = context.revision().is_some();
        let projects = registered
            .into_iter()
            .filter_map(|folder| {
                let found = resolved.folder_of(&folder.project, folder.profile.as_deref());
                let found = found.transpose()?;
                if commit && found.as_ref().is_err_and(names_absence) {
                    return None;
                }
                let route = found.and_then(|root| WorktreeRoute::for_root(&root));
                Some((folder.root, route))
            })
            .collect();
        let call = CallRoute {
            forwarded_by: None,
            route,
            projects,
            checkouts: resolved.into_checkouts(),
        };
        Ok((call, profile))
    })
    .await
    .map_err(|error| errors::mcp::proxy_task_failed().source(error).error())?
}

/// Accepts a read that names no worktree of the repository that holds `root` when that
/// repository has one checkout.
///
/// # Errors
/// Returns `context_required` with one row per worktree when it has several, and
/// `proxy_task_failed` when the lookup does not finish.
async fn one_checkout(root: Arc<Path>) -> Result<(), RiftError> {
    let worktrees =
        tokio::task::spawn_blocking(move || crate::context::AddressWorktrees::of(&root))
            .await
            .map_err(|error| errors::mcp::proxy_task_failed().source(error).error())?;
    match worktrees {
        Some(worktrees) => Err(worktrees.context_required()),
        None => Ok(()),
    }
}

/// `request` with the registered project taken out of its `context` string: the backend
/// of that project serves the project as its own files.
fn without_context_project(mut request: CallToolRequestParams) -> CallToolRequestParams {
    let context = request
        .arguments
        .as_mut()
        .and_then(|arguments| arguments.get_mut("context"));
    if let Some(serde_json::Value::String(value)) = context
        && let Ok(parsed) = rift_protocol::context::ReadContext::parse(value)
        && parsed.project().is_some()
    {
        let lacks = rift_protocol::context::ReadContext::search_lacks_worktree(value);
        *value = package::written_context(&parsed.without_project(), lacks);
    }
    request
}

/// Serves agents over stdio MCP, forwarding every request to the
/// workspace's elected server, as the build `checkout` describes.
///
/// `output` selects which representations of tool answers the proxy
/// forwards; it stays fixed for the proxy's lifetime and across upstream
/// reconnects.
///
/// Serving starts immediately: a background warmup attempts the first
/// upstream connect - starting a server when the workspace has none - and
/// each request that arrives earlier waits on the same single-flight
/// connect. Stdout carries protocol frames only; diagnostics go to
/// tracing/stderr, and the upstream bearer token appears in neither.
///
/// # Errors
///
/// Returns a registered error for initialization or service-task failure.
///
/// # Cancel safety
///
/// Dropping this future closes the owned MCP service and the upstream
/// connection; the detached server keeps serving the workspace.
pub async fn serve_proxy(
    root: &Path,
    checkout: BuildCheckout,
    output: OutputPolicy,
    projects: &[String],
    home: Option<&Path>,
) -> Result<(), RiftError> {
    rift_tracing::info!(
        component = "mcp",
        transport = "stdio",
        phase = "start",
        "MCP proxy starting"
    );
    let configuration = rift_server::load_configuration(root)?;
    let registrations =
        projects::Registrations::accept(root, &configuration.projects, projects, home)?
            .with_profiles(root, &configuration)?;
    let identity = crate::identity::product_identity(checkout)
        .await
        .map_err(|error| errors::mcp::proxy_identity_failed().source(error).error())?;
    let proxy =
        RiftProxy::with_configuration(root, identity, output, &configuration.server, registrations);
    // The proxy outlives its starting worktree. Opening a repository also reads the
    // process's current directory, even when the repository path is absolute.
    if let Some(repository) = &proxy.repository {
        std::env::set_current_dir(&repository.common).map_err(|error| {
            errors::mcp::proxy_initialization_failed()
                .source(error)
                .error()
        })?;
    }
    let warmup = tokio::spawn(warm_up(proxy.clone()));
    let outcome = Box::pin(serve_connection(proxy, crate::transport::guarded_stdio())).await;
    warmup.abort();
    outcome
}

/// The registrations a proxy started at `root` accepts: one configuration load, the saved
/// projects, and the profiles of the primary project and of each registered project.
///
/// # Errors
///
/// Returns the configuration refusal the proxy would answer with at start.
fn served_registrations(
    root: &Path,
    home: Option<&Path>,
) -> Result<projects::Registrations, RiftError> {
    let configuration = rift_server::load_configuration(root)?;
    projects::Registrations::accept(root, &configuration.projects, &[], home)?
        .with_profiles(root, &configuration)
}

/// Refuses the `[projects]` entry `entry`, a name and its path, of the project at `root` when
/// a proxy started there would refuse its folder.
///
/// # Errors
///
/// Returns the refusal of a path that names no folder, or the project's own folder.
pub(crate) fn accept_project(
    root: &Path,
    entry: (&str, &str),
    home: Option<&Path>,
) -> Result<(), RiftError> {
    projects::accept_entry(root, entry, home)
}

/// The indexes a proxy started at `root` serves besides `root` itself, as what each
/// serves and its root: the primary project's profiles, each saved project, and each
/// registered project's own profiles, ordered by registration name.
///
/// # Errors
///
/// Returns the configuration refusal the proxy would answer with at start.
pub(crate) fn served_indexes(
    root: &Path,
    home: Option<&Path>,
) -> Result<Vec<(crate::index_management::IndexScope, std::path::PathBuf)>, RiftError> {
    Ok(served_registrations(root, home)?
        .scoped_entries()
        .map(|(scope, path)| (scope.clone(), path.to_path_buf()))
        .collect())
}

/// [`served_indexes`] by registration name.
///
/// # Errors
///
/// Returns the configuration refusal the proxy would answer with at start.
pub(crate) fn served_projects(
    root: &Path,
    home: Option<&Path>,
) -> Result<Vec<(String, std::path::PathBuf)>, RiftError> {
    Ok(served_registrations(root, home)?
        .entries()
        .map(|(name, path)| (name.to_owned(), path.to_path_buf()))
        .collect())
}

// A forwarded HTTP call has no session after its reply. Keep one lock for
// each backend until the stdio connection that made the calls closes.
pub(crate) const COMPARISON_CLIENT: &str = "rift/comparisonClient";
type ClientLock = std::sync::OnceLock<Option<tempfile::NamedTempFile>>;

fn comparison_client(proxy: &RiftProxy) -> Option<tempfile::NamedTempFile> {
    // The proxy and server may have different temporary directories. Only
    // the random file name crosses the connection, never a caller's path.
    let directory = proxy.repository.as_ref().map_or_else(
        || serving_state_directory(&proxy.root),
        |repo| repo.common.join(rift_core::constants::RIFT_STATE_DIRECTORY),
    );
    let file = tempfile::Builder::new()
        .prefix("rift-client-")
        .rand_bytes(24)
        .tempfile_in(directory)
        .ok()?;
    file.as_file().try_lock().ok()?;
    Some(file)
}

pub(crate) fn client_connected(directory: &Path, name: &str) -> bool {
    name.strip_prefix("rift-client-")
        .is_some_and(|id| id.len() == 24 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        && crate::election::open_regular_file(&directory.join(name)).is_ok_and(|file| {
            matches!(
                file.try_lock_shared(),
                Err(std::fs::TryLockError::WouldBlock)
            )
        })
}

/// Serves one proxy over `transport` through initialization, quit, and
/// shutdown.
///
/// Split from [`serve_proxy`] so initialization failure and quit handling
/// are testable without live stdio I/O.
async fn serve_connection<Transport, TransportError, Adapter>(
    mut proxy: RiftProxy,
    transport: Transport,
) -> Result<(), RiftError>
where
    Transport: rmcp::transport::IntoTransport<RoleServer, TransportError, Adapter>,
    TransportError: std::error::Error + Send + Sync + 'static,
{
    let mut clients = Vec::new();
    let mut attach = |backend: &mut RiftProxy| {
        let client = Arc::new(ClientLock::new());
        backend.client = Arc::downgrade(&client);
        clients.push(client);
    };
    attach(&mut proxy);
    for backend in Arc::make_mut(&mut proxy.backends).values_mut() {
        attach(backend);
    }
    let checkouts = CheckoutWatch::of(&proxy.root).await;
    // Taken before the client can list the tools, so no crossing after its listing is lost.
    let several = checkouts.several();
    let served = crate::output::ServedResults {
        service: proxy,
        streams: ListenStreams::new(Arc::clone(&checkouts)),
    };
    let service = served.serve(transport).await.map_err(|error| {
        errors::mcp::proxy_initialization_failed()
            .source(error)
            .error()
    })?;
    // A client that opened with `initialize` gets the notification on its connection. One
    // on the 2026-07-28 protocol gets it on the `subscriptions/listen` stream it opens.
    let peer = service.peer().clone();
    let watcher = peer.peer_info().is_some().then(|| {
        tokio::spawn(async move {
            let changed = move || {
                let peer = peer.clone();
                async move { peer.notify_tool_list_changed().await.is_ok() }
            };
            checkouts.report(several, changed).await;
        })
    });
    rift_tracing::info!(
        component = "mcp",
        transport = "stdio",
        outcome = "ok",
        "MCP proxy ready"
    );
    let reason = service.waiting().await;
    drop(clients);
    if let Some(watcher) = watcher {
        watcher.abort();
    }
    let outcome = reason
        .map_err(|error| errors::mcp::proxy_task_failed().source(error).error())
        .and_then(quit_reason_result);
    rift_tracing::info!(
        component = "mcp",
        transport = "stdio",
        outcome = if outcome.is_ok() { "ok" } else { "error" },
        "MCP proxy stopped"
    );
    outcome
}

/// Maps a service quit reason to its outcome.
///
/// Split from [`serve_connection`] so the mapping is testable without live
/// stdio I/O.
fn quit_reason_result(reason: QuitReason) -> Result<(), RiftError> {
    match reason {
        QuitReason::Closed | QuitReason::Cancelled => Ok(()),
        QuitReason::JoinError(error) => errors::mcp::proxy_task_failed().source(error).fail(),
        _ => errors::mcp::proxy_unexpected_quit().fail(),
    }
}

/// Attempts the first upstream connect before any request needs it.
///
/// Best effort: a workspace that cannot produce a server yet only logs -
/// the agent session still starts, and each request surfaces its own
/// refusal until the server comes up.
///
/// # Cancel safety
///
/// Dropping this future abandons the warmup; the next request connects on
/// demand through the same single-flight slot.
async fn warm_up(proxy: RiftProxy) {
    if let Err(refusal) = proxy.leased_peer(None).await {
        rift_tracing::warn!(
            component = "mcp",
            refusal = %refusal,
            "upstream warmup did not connect"
        );
    }
}

/// The stdio-facing proxy: forwards agent traffic to one upstream server.
///
/// Clones share the upstream slot and the advertised info, so the warmup
/// task and the serving handler act on one connection.
#[derive(Clone, Debug)]
struct RiftProxy {
    client: std::sync::Weak<ClientLock>,
    root: Arc<Path>,
    repository: Option<ConnectionRepository>,
    accepted_root: Option<Arc<Path>>,
    owner: SymbolNamespace,
    identity: Arc<ProductIdentity>,
    executable: Arc<Result<ClientExecutable, RiftError>>,
    /// The instructions every advertisement carries, built from the canonical primary root
    /// when the proxy starts, so the first answer has them before any upstream connect.
    instructions: Arc<str>,
    upstream: Arc<tokio::sync::Mutex<UpstreamSlot>>,
    advertised: Arc<std::sync::Mutex<Option<ServerConfig>>>,
    /// How long one forwarded request may go unanswered: see [`forward_budget`].
    server: Arc<ServerConfiguration>,
    /// Which representations of tool answers this proxy forwards. It lives
    /// here, not on the upstream slot, so a reconnect keeps it.
    output: OutputPolicy,
    /// Named roots retained for this connection, including reconnects.
    registrations: Arc<projects::Registrations>,
    backends: Arc<BTreeMap<String, RiftProxy>>,
    /// The registered project this proxy forwards to, as the client's workspace names it;
    /// `None` for the primary project and a profile of the primary project.
    project: Option<Arc<projects::ProjectNaming>>,
    candidate_views: Arc<candidates::CandidateViews>,
    query_routes: Arc<query::QueryRoutes>,
}

/// Repository identity and project position survive removal of the client's checkout.
#[derive(Clone, Debug)]
struct ConnectionRepository {
    common: PathBuf,
    relative: PathBuf,
    worktree: rift_protocol::context::Worktree,
}

impl ConnectionRepository {
    fn worktrees(&self) -> Result<Vec<crate::context::ContextWorktree>, RiftError> {
        Ok(rift_history::Repository::worktrees_at(&self.common)?
            .iter()
            .map(crate::context::ContextWorktree::from_git)
            .collect())
    }

    fn missing(&self) -> RiftError {
        let rows = self.worktrees().map_or_else(
            |error| error.to_string(),
            |worktrees| crate::context::worktree_rows(&worktrees),
        );
        errors::server::context_worktree_unknown()
            .worktree(rift_core::excerpt(self.worktree.as_str()))
            .worktrees(rows)
            .error()
    }

    fn start(&self) -> Result<Arc<Path>, RiftError> {
        let worktrees = self.worktrees()?;
        worktrees
            .iter()
            .map(|worktree| worktree.root().join(&self.relative))
            .find(|folder| folder.is_dir())
            .map(Arc::from)
            .ok_or_else(|| self.missing())
    }
}

/// Repository discovery shared by the projects and profiles of one proxy.
#[derive(Default)]
struct ConnectionRepositories {
    checkouts: BTreeMap<PathBuf, (PathBuf, rift_protocol::context::Worktree)>,
    #[cfg(test)]
    discoveries: usize,
}

impl ConnectionRepositories {
    fn of(&mut self, root: &Path) -> Option<ConnectionRepository> {
        // A folder missing at startup has no retained checkout to recover.
        if !root.is_dir() {
            return None;
        }
        // Find the nearest Git entry so a nested repository keeps its own identity.
        let checkout = root
            .ancestors()
            .find(|folder| folder.join(".git").exists())?;
        if !self.checkouts.contains_key(checkout) {
            let repository = rift_history::Repository::open(root).ok()?;
            let worktrees = repository.worktrees().ok()?;
            #[cfg(test)]
            {
                self.discoveries += 1;
            }
            for worktree in worktrees {
                let name = worktree
                    .name()
                    .map_or(rift_protocol::context::Worktree::Main, |name| {
                        rift_protocol::context::Worktree::Name(name.to_owned())
                    });
                self.checkouts.insert(
                    worktree.root().to_path_buf(),
                    (repository.common_directory().to_path_buf(), name),
                );
            }
        }
        let (common, worktree) = self.checkouts.get(checkout)?;
        Some(ConnectionRepository {
            common: common.clone(),
            relative: root.strip_prefix(checkout).ok()?.to_path_buf(),
            worktree: worktree.clone(),
        })
    }
}

/// The proxy's one upstream connection and the generation counter that
/// keeps reconnects single-flight.
#[derive(Debug)]
struct UpstreamSlot {
    connected: Option<Upstream>,
    connecting: Option<Arc<ConnectAttempt>>,
    generation_next: u64,
}

/// One connection result shared by callers that arrived while it ran.
#[derive(Debug)]
struct ConnectAttempt {
    result: std::sync::Mutex<Option<Result<(), RiftError>>>,
    finished: tokio::sync::Notify,
}

impl ConnectAttempt {
    fn pending() -> Self {
        Self {
            result: std::sync::Mutex::new(None),
            finished: tokio::sync::Notify::new(),
        }
    }

    fn complete(&self, result: Result<(), RiftError>) {
        *self.lock_result() = Some(result);
        self.finished.notify_waiters();
    }

    async fn outcome(&self) -> Result<(), RiftError> {
        loop {
            let notified = self.finished.notified();
            if let Some(result) = self.lock_result().clone() {
                return result;
            }
            notified.await;
        }
    }

    fn lock_result(&self) -> std::sync::MutexGuard<'_, Option<Result<(), RiftError>>> {
        match self.result.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl UpstreamSlot {
    fn empty() -> Self {
        Self {
            connected: None,
            connecting: None,
            generation_next: 0,
        }
    }

    /// Whether a sibling removed or replaced the connection this send used.
    fn retired(&self, generation: u64) -> bool {
        self.connected
            .as_ref()
            .is_none_or(|current| current.generation != generation)
    }

    fn begin_connection(&mut self) -> (Arc<ConnectAttempt>, bool) {
        if let Some(attempt) = &self.connecting {
            return (Arc::clone(attempt), false);
        }
        let attempt = Arc::new(ConnectAttempt::pending());
        self.connecting = Some(Arc::clone(&attempt));
        (attempt, true)
    }

    fn finish_connection(&mut self, attempt: &Arc<ConnectAttempt>) {
        if self
            .connecting
            .as_ref()
            .is_some_and(|running| Arc::ptr_eq(running, attempt))
        {
            self.connecting = None;
        }
    }
}

/// One live upstream connection. Dropping it cancels the connection's
/// transport tasks, so a replaced upstream never leaks its dead connection.
#[derive(Debug)]
struct Upstream {
    running: RunningService<RoleClient, ()>,
    generation: u64,
}

impl RiftProxy {
    /// A proxy for the workspace at `root`, bounding its forwards by the
    /// `[server]` table the workspace accepts when the proxy starts, and
    /// forwarding tool answers as `output` selects.
    #[cfg(test)]
    fn new(root: &Path, identity: ProductIdentity, output: OutputPolicy) -> Self {
        let server = ConfigurationState::accept(root).server_configuration();
        Self::with_configuration(
            root,
            identity,
            output,
            &server,
            projects::Registrations::accept(
                root,
                &rift_protocol::configuration::ProjectsConfiguration::default(),
                &[],
                None,
            )
            .expect("the fixture has an accepted primary root"),
        )
    }

    fn with_configuration(
        root: &Path,
        identity: ProductIdentity,
        output: OutputPolicy,
        server: &ServerConfiguration,
        registrations: projects::Registrations,
    ) -> Self {
        let root: Arc<Path> = registrations
            .primary_root()
            .map_or_else(|| Arc::from(root), Arc::from);
        let mut repositories = ConnectionRepositories::default();
        let executable = Arc::new(ClientExecutable::current());
        let backends = registrations
            .entries()
            .map(|(name, root)| {
                let mut backend = Self::for_owner(
                    root,
                    SymbolNamespace::Local,
                    identity.clone(),
                    output,
                    Arc::new(registrations.server(name).unwrap_or(server).clone()),
                    repositories.of(root),
                    Arc::clone(&executable),
                );
                backend.accepted_root = Some(Arc::from(root));
                backend.project = registrations.naming(name).map(Arc::new);
                (name.to_owned(), backend)
            })
            .collect();
        // A proxy can start in a linked worktree. Its server takes the
        // process limits from the same main worktree for every route.
        let mut primary = server.clone();
        let repository = repositories.of(&root);
        if let Some(repository) = &repository
            && (repository.worktree != rift_protocol::context::Worktree::Main
                || !repository.relative.as_os_str().is_empty())
            && let Some(serving) = crate::repository::repository_serving(&root)
        {
            primary.limits = serving.server.limits;
        }
        let mut proxy = Self::for_owner(
            &root,
            SymbolNamespace::Local,
            identity,
            output,
            Arc::new(primary),
            repository,
            executable,
        );
        proxy.accepted_root = registrations.primary_root().map(Arc::from);
        if let Some(primary) = registrations.primary_root() {
            proxy.instructions = Arc::from(crate::server::instructions(primary));
        }
        proxy.registrations = Arc::new(registrations);
        proxy.backends = Arc::new(backends);
        proxy
    }

    fn for_owner(
        root: &Path,
        owner: SymbolNamespace,
        identity: ProductIdentity,
        output: OutputPolicy,
        server: Arc<ServerConfiguration>,
        repository: Option<ConnectionRepository>,
        executable: Arc<Result<ClientExecutable, RiftError>>,
    ) -> Self {
        Self {
            client: std::sync::Weak::new(),
            root: Arc::from(root),
            repository,
            accepted_root: None,
            owner,
            identity: Arc::new(identity),
            executable,
            instructions: Arc::from(crate::server::instructions(root)),
            upstream: Arc::new(tokio::sync::Mutex::new(UpstreamSlot::empty())),
            advertised: Arc::new(std::sync::Mutex::new(None)),
            server,
            output,
            registrations: Arc::new(projects::Registrations::default()),
            backends: Arc::new(BTreeMap::new()),
            project: None,
            candidate_views: Arc::new(candidates::CandidateViews::default()),
            query_routes: Arc::new(query::QueryRoutes::default()),
        }
    }

    /// A forwarded `tools/call` answer, as this proxy's output policy
    /// selects it.
    ///
    /// Only a completed result carries `structuredContent`; an input
    /// request and a task pass through untouched.
    fn selected_response(&self, response: CallToolResponse) -> CallToolResponse {
        match response {
            CallToolResponse::Complete(result) => {
                CallToolResponse::Complete(self.output.select_result(result))
            }
            other => other,
        }
    }

    /// The worktree the `context` string of `request` names, resolved in the repository
    /// that holds this proxy's root; `None` for a call without one, which reads the only
    /// checkout. A comparison prefers the side that reads live files, see
    /// [`change::route_side`].
    ///
    /// A context that names a profile routes the profile's backend to that profile's root
    /// inside the named worktree; one without a profile routes this proxy to the worktree.
    /// A context that names a registered project resolves its worktree, revision and
    /// profile in that project's repository and routes that project's backend. Every other
    /// project and profile of the same repository is routed to its folder in that worktree.
    ///
    /// A context that needs a worktree and names none takes the one [`Self::name_worktrees`]
    /// finds, and the call carries it from here on.
    ///
    /// # Errors
    /// Returns the refusal of [`Self::name_worktrees`], `context_project_unknown` with one
    /// row per registered project for a project no registration names, and the refusal of
    /// [`context_route`] for a context the repository cannot resolve.
    async fn call_route(
        &self,
        request: &mut CallToolRequestParams,
        meta: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Option<CallRoute>, RiftError> {
        self.name_worktrees(request, meta).await?;
        let written = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("context"));
        let context = match written {
            Some(serde_json::Value::String(value)) => {
                Some(rift_protocol::context::ReadContext::parse(value)?)
            }
            _ => change::route_side(request),
        };
        let Some(context) = context else {
            return Ok(None);
        };
        let start = self.context_start(&context).await?;
        let project = context.project().map(str::to_owned);
        let defer_revision = request.name == "change"
            || (matches!(
                request.name.as_ref(),
                "search" | "search_retrieval" | "sources"
            ) && context.revision().is_some());
        let (mut call, profile) = context_routes(
            &start,
            context.without_project(),
            self.registered_folders(),
            defer_revision,
        )
        .await?;
        let key = match (project, profile) {
            (None, None) => None,
            (None, Some(name)) => Some(identity::profile_key(&name)),
            (Some(project), None) => Some(project),
            (Some(project), Some(name)) => Some(identity::project_profile_key(&project, &name)),
        };
        call.forwarded_by = match key {
            Some(key) => self
                .backends
                .get(&key)
                .map(|backend| Arc::clone(&backend.root)),
            None => Some(Arc::clone(&self.root)),
        };
        Ok(Some(call))
    }

    /// The served project with every registered project and profile this proxy forwards to;
    /// none when it is the only one, whose route the context gives.
    fn registered_folders(&self) -> Vec<RegisteredFolder> {
        if self.backends.is_empty() {
            return Vec::new();
        }
        let registered = self.backends.iter().filter_map(|(key, backend)| {
            let (project, profile) = identity::backend_context_owner(key);
            let project = match project {
                Some(name) => Arc::from(self.registrations.project_root(&name)?),
                None => Arc::clone(&self.root),
            };
            Some(RegisteredFolder {
                root: Arc::clone(&backend.root),
                project,
                profile,
            })
        });
        let served = RegisteredFolder {
            root: Arc::clone(&self.root),
            project: Arc::clone(&self.root),
            profile: None,
        };
        std::iter::once(served).chain(registered).collect()
    }

    /// Names the worktree of each context of `request` that needs one and names none, a
    /// context left out included: the worktree holding the working folder the client sends in
    /// `meta`. A folder outside every checkout is ignored, and a context that names a
    /// registered project takes no folder of this repository. A search under a package
    /// without a folder stays as it is, and its query decides whether it needs a worktree.
    ///
    /// # Errors
    /// Returns `context_required` with one row per worktree for a context that still names
    /// none in a repository with several checkouts, and `context_project_unknown` with one
    /// row per registered project for a project no registration names.
    async fn name_worktrees(
        &self,
        request: &mut CallToolRequestParams,
        meta: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), RiftError> {
        let contexts =
            crate::schema::contexts_without_worktree(&request.name, request.arguments.as_ref());
        if contexts.is_empty() {
            return Ok(());
        }
        let folder = self.client_worktree(meta).await;
        for unnamed in contexts {
            let own = unnamed.context.project().is_none();
            let Some(folder) = folder.as_ref().filter(|_| own) else {
                if unnamed.required {
                    if own
                        && !self.root.is_dir()
                        && let Some(repository) = &self.repository
                    {
                        return Err(repository.missing());
                    }
                    one_checkout(self.context_start(&unnamed.context).await?).await?;
                }
                continue;
            };
            let named = unnamed.context.with_worktree(folder.clone());
            request.arguments.get_or_insert_default().insert(
                unnamed.argument.to_owned(),
                serde_json::Value::String(named.value()),
            );
        }
        Ok(())
    }

    /// The folder whose repository resolves `context`: the root of the registered project
    /// it names, or this proxy's root for the served project.
    ///
    /// # Errors
    /// Returns `context_project_unknown` with one row per registered project for a project
    /// no registration names.
    async fn context_start(
        &self,
        context: &rift_protocol::context::ReadContext,
    ) -> Result<Arc<Path>, RiftError> {
        match context.project() {
            Some(project) => self.project_start(project),
            None if !self.root.is_dir() => {
                let Some(repository) = self.repository.clone() else {
                    return Ok(Arc::clone(&self.root));
                };
                tokio::task::spawn_blocking(move || repository.start())
                    .await
                    .map_err(|error| errors::mcp::forward_failed().source(error).error())?
            }
            None => Ok(Arc::clone(&self.root)),
        }
    }

    /// The root of the registered project `project`, whose repository resolves a context
    /// that names it.
    ///
    /// # Errors
    /// Returns `context_project_unknown` with one row per registered project for a project
    /// no registration names.
    fn project_start(&self, project: &str) -> Result<Arc<Path>, RiftError> {
        let root = self.registrations.project_root(project).ok_or_else(|| {
            errors::server::context_project_unknown()
                .project(project)
                .projects(self.registrations.listed_projects())
                .error()
        })?;
        if let Some(registered) = self
            .backends
            .get(project)
            .and_then(|backend| backend.project.as_ref())
        {
            registered.accept_root()?;
        }
        Ok(Arc::from(root))
    }

    /// The worktree that holds the working folder the client sends in `meta`, resolved
    /// through symlinks and named by that folder; `None` without a folder, or for one outside
    /// every checkout of this repository.
    async fn client_worktree(
        &self,
        meta: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<rift_protocol::context::Worktree> {
        let folder = client_working_folder(meta)?
            .into_os_string()
            .into_string()
            .ok()?;
        let worktree = rift_protocol::context::Worktree::Path(folder);
        let context =
            rift_protocol::context::ReadContext::default().with_worktree(worktree.clone());
        let start = self.context_start(&context).await.ok()?;
        let _route = context_route(&start, context).await.ok()?;
        Some(worktree)
    }

    /// Reads one `tools/call` through the route its tool and selectors name.
    async fn read_call(
        &self,
        request: CallToolRequestParams,
    ) -> Result<Result<CallToolResponse, ErrorData>, RiftError> {
        if let Some(answer) = self.routed_read(&request).await? {
            return Ok(answer);
        }
        let backend = self.call_backend(&request)?;
        backend.forward_read(without_context_project(request)).await
    }

    /// The route this proxy takes for the call being served; `None` when it reads its own
    /// root, as it does outside a call and for a project of another repository.
    ///
    /// # Errors
    /// Returns why the worktree the call names has no folder for the project or profile this
    /// proxy forwards to.
    fn own_route(&self) -> Result<Option<WorktreeRoute>, RiftError> {
        CALL_ROUTE
            .try_with(|call| call.of(&self.root))
            .unwrap_or(Ok(None))
    }

    /// Whether the worktree the call being served names lacks the project or profile this
    /// proxy forwards to, so a search of every scope finds nothing there.
    fn is_absent(&self) -> bool {
        self.own_route().is_err_and(|error| names_absence(&error))
    }

    /// `request`, carrying the route this proxy takes for the call being served.
    ///
    /// # Errors
    /// Returns the refusal of [`Self::own_route`].
    fn routed(&self, mut request: ClientRequest) -> Result<ClientRequest, RiftError> {
        if let Some(route) = self.own_route()? {
            request.extensions_mut().insert(route);
        }
        Ok(request)
    }

    /// The root this connection reads for the call being served: the folder of the worktree or
    /// profile the call routes it to, or else the accepted root of its project.
    fn call_root(&self) -> Option<Arc<Path>> {
        self.own_route()
            .ok()
            .flatten()
            .and_then(|route| route.root().map(Arc::from))
            .or_else(|| self.accepted_root.clone())
    }

    fn call_backend(&self, request: &CallToolRequestParams) -> Result<&Self, RiftError> {
        if request.name == "symbols" {
            return match serde_json::from_value::<rift_protocol::mcp_symbol::SymbolsParams>(
                request.arguments.clone().unwrap_or_default().into(),
            ) {
                Ok(params) => match candidates::candidate_route(params.context.as_ref()) {
                    Ok(route) => self.candidate_backend(request, &route, params.source.as_ref()),
                    Err(_) => Ok(self),
                },
                Err(_) => Ok(self),
            };
        }
        let Some(arguments) = request.arguments.as_ref() else {
            return Ok(self);
        };
        let traversal = arguments.get("traversal");
        // A context string names a worktree, which the call's route reads, and a profile,
        // which names its backend.
        let identity_owner = arguments
            .get("context")
            .map(|value| rift_protocol::identity::mcp_context_namespace(value.clone()))
            .transpose()
            .map_err(|_| Self::scope_refusal(request, "context"))?;
        let scope = arguments
            .get("scope")
            .map(|value| serde_json::from_value::<rift_protocol::read::SearchScope>(value.clone()))
            .transpose()
            .map_err(|_| Self::scope_refusal(request, "scope"))?;
        let scope_owner = match &scope {
            Some(rift_protocol::read::SearchScope::Local) => Some(SymbolNamespace::Local),
            Some(scope) => scope.project_namespace(),
            None => None,
        };
        if let (Some(identity), Some(scope)) = (&identity_owner, &scope_owner)
            && identity != scope
        {
            return Err(Self::scope_refusal(request, "scope"));
        }
        if traversal.is_none()
            && matches!(scope, Some(rift_protocol::read::SearchScope::All))
            && self.registrations.names().next().is_some()
        {
            return errors::server::read_unavailable()
                .operation(request.name.as_ref())
                .detail("registered project aggregation is unavailable")
                .fail();
        }
        let selected = scope_owner.or(identity_owner);
        match selected
            .as_ref()
            .and_then(|owner| identity::backend_key(&owner.address_namespace()))
        {
            Some(name) => {
                if matches!(scope, Some(rift_protocol::read::SearchScope::Global))
                    || (traversal.is_none()
                        && matches!(scope, Some(rift_protocol::read::SearchScope::All)))
                {
                    return Err(Self::scope_refusal(request, "scope"));
                }
                self.backends
                    .get(&name)
                    .ok_or_else(|| self.registrations.refusal(&name, &request.name, "scope"))
            }
            _ => Ok(self),
        }
    }

    fn scope_refusal(request: &CallToolRequestParams, field: &str) -> RiftError {
        errors::mcp::parameter_invalid()
            .tool(request.name.as_ref())
            .field(field)
            .accepted("local, global, all, or an accepted named project")
            .error()
    }

    /// A forwarded `resources/read` answer, as this proxy's output policy
    /// selects it.
    ///
    /// Only a completed read carries contents; an input request passes
    /// through untouched.
    fn selected_resource(&self, response: ReadResourceResponse) -> ReadResourceResponse {
        match response {
            ReadResourceResponse::Complete(result) => {
                ReadResourceResponse::Complete(self.output.select_resource(result))
            }
            other => other,
        }
    }

    /// A peer for one forward attempt, plus the generation it belongs to.
    ///
    /// `observed` is the generation whose connection failed the caller's
    /// previous attempt, or `None` on a first attempt. The slot's mutex is
    /// held only to clone the peer or join one shared connection attempt -
    /// never across a connect or forward. Concurrent callers receive the
    /// same terminal connection result, including a refusal.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future leaves its bounded shared connection attempt
    /// running for other callers.
    async fn leased_peer(
        &self,
        observed: Option<u64>,
    ) -> Result<(Peer<RoleClient>, u64), RiftError> {
        loop {
            let (attempt, starts) = {
                let mut slot = self.upstream.lock().await;
                if let Some(current) = &slot.connected
                    && reuse_current(current.generation, observed)
                {
                    return Ok((current.running.peer().clone(), current.generation));
                }
                // A connection matching `observed` failed the caller. Drop
                // it before joining or starting its replacement.
                drop(slot.connected.take());
                slot.begin_connection()
            };
            if starts {
                self.start_connection(Arc::clone(&attempt));
            }
            attempt.outcome().await?;
        }
    }

    /// Starts one bounded connection attempt and publishes its result to
    /// every caller that joined it.
    fn start_connection(&self, attempt: Arc<ConnectAttempt>) {
        let proxy = self.clone();
        tokio::spawn(async move {
            let connected = match proxy
                .context_start(&rift_protocol::context::ReadContext::default())
                .await
            {
                Ok(root) => {
                    connect_upstream_for_owner(
                        &root,
                        &proxy.owner,
                        &proxy.identity,
                        &proxy.executable,
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            let result = match connected {
                Ok(running) => {
                    proxy.mirror_advertised(&running);
                    let mut slot = proxy.upstream.lock().await;
                    let generation = slot.generation_next;
                    slot.generation_next += 1;
                    slot.connected = Some(Upstream {
                        running,
                        generation,
                    });
                    slot.finish_connection(&attempt);
                    Ok(())
                }
                Err(refusal) => {
                    proxy.upstream.lock().await.finish_connection(&attempt);
                    Err(refusal)
                }
            };
            attempt.complete(result);
        });
    }

    /// Forwards one request to the upstream, reading its answer through `answer`.
    ///
    /// A transport-shaped failure marks the held connection dead, and the
    /// request is sent again on a freshly leased connection as often as
    /// [`Resends`] allows; every other failure maps straight through
    /// [`forwarded_error`], and an answer of another kind than `answer` reads
    /// refuses as an unexpected response. All sends of the request share the
    /// proxy's forward budget, and a send that outlives what is left of it is
    /// cancelled on the server and refuses as the registered forwarding error.
    /// A request whose client stopped waiting is not sent again.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future abandons the forward; a reconnect another
    /// request started is unaffected.
    async fn forward<Value>(
        &self,
        request: ClientRequest,
        answer: fn(ServerResult) -> Option<Value>,
    ) -> Result<Value, ErrorData> {
        self.forward_registered(request, answer)
            .await
            .map_err(|error| error.mcp().tool_error(wire::ErrorPhase::Read))?
    }

    fn request_budget(&self, request: &ClientRequest) -> Duration {
        let operation = match request {
            ClientRequest::CallToolRequest(call) => call.params.name.as_ref(),
            ClientRequest::ReadResourceRequest(read)
                if crate::resource::is_map_uri(&read.params.uri) =>
            {
                "map"
            }
            ClientRequest::ReadResourceRequest(read)
                if read
                    .params
                    .uri
                    .starts_with(rift_protocol::identity::SOURCE_ADDRESS_PREFIX) =>
            {
                "sources"
            }
            _ => "",
        };
        forward_budget(&self.server, operation)
    }

    /// Sends a feedback call once. Losing the response leaves storage unconfirmed.
    async fn forward_feedback(
        &self,
        request: CallToolRequestParams,
    ) -> Result<Result<CallToolResponse, ErrorData>, RiftError> {
        let (peer, generation) = self.leased_peer(None).await?;
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(request));
        let budget = self.request_budget(&request);
        match self.answered(&peer, request, budget).await {
            Ok(Ok(ServerResult::CallToolResult(result))) => {
                Ok(Ok(CallToolResponse::Complete(result)))
            }
            Ok(Err(ServiceError::McpError(error))) => Ok(Err(error)),
            Ok(Err(ref error)) if transport_failed(error) => {
                let mut slot = self.upstream.lock().await;
                if slot
                    .connected
                    .as_ref()
                    .is_some_and(|current| current.generation == generation)
                {
                    drop(slot.connected.take());
                }
                Err(crate::feedback::unconfirmed(
                    "the workspace server connection closed before confirmation",
                ))
            }
            _ => Err(crate::feedback::unconfirmed(
                "the workspace server returned no confirmation",
            )),
        }
    }

    async fn forward_registered<Value>(
        &self,
        request: ClientRequest,
        answer: fn(ServerResult) -> Option<Value>,
    ) -> Result<Result<Value, ErrorData>, RiftError> {
        if let Some(project) = &self.project {
            project.accept_root()?;
        }
        let mut request = self.routed(request)?;
        let reads_workspace = matches!(
            request,
            ClientRequest::CallToolRequest(_) | ClientRequest::ReadResourceRequest(_)
        );
        if reads_workspace && request.extensions().get::<WorktreeRoute>().is_none() {
            if self.root.is_dir() {
                request
                    .extensions_mut()
                    .insert(WorktreeRoute::for_root(&self.root)?);
            } else if let Some(repository) = &self.repository {
                return Err(repository.missing());
            }
        }
        let mut resends = Resends::default();
        let mut budget = self.request_budget(&request);
        let mut lost = None;
        loop {
            let (peer, generation) = tokio::select! {
                biased;
                () = crate::blocking::request_ended() => {
                    return forwarded_error(ServiceError::Cancelled { reason: None }).map(Err);
                }
                leased = self.leased_peer(lost) => leased?,
            };
            // The server has created its state directory by the time it answers the lease.
            self.attach_comparison_client(&mut request);
            let sent = tokio::time::Instant::now();
            let failure = match self.answered(&peer, request.clone(), budget).await? {
                Ok(result) => return answered_as(self.named(result), answer).map(Ok),
                Err(error) => error,
            };
            // A sibling may have dropped this generation to reconnect. Its close did not
            // establish that this request reached another server.
            let retired = self.upstream.lock().await.retired(generation);
            if !resends.follow(&failure, retired) {
                return forwarded_error(failure).map(Err);
            }
            rift_tracing::info!(
                component = "mcp",
                failure = %failure,
                "upstream connection lost; reconnecting"
            );
            budget = budget.saturating_sub(sent.elapsed());
            lost = Some(generation);
        }
    }

    fn attach_comparison_client(&self, request: &mut ClientRequest) {
        // A search can carry a comparison inside the query text.
        if let ClientRequest::CallToolRequest(call) = request
            && (matches!(call.params.name.as_ref(), "change" | "search")
                || call
                    .params
                    .arguments
                    .as_ref()
                    .is_some_and(|args| args.contains_key("change")))
            && let Some(client) = self.client.upgrade()
            && let Some(file) = client.get_or_init(|| comparison_client(self))
            && let Some(name) = file.path().file_name().and_then(std::ffi::OsStr::to_str)
        {
            request
                .get_meta_mut()
                .insert(COMPARISON_CLIENT.into(), name.into());
        }
    }

    /// `result`, with a registered project's configuration refusal naming its file as the
    /// client's workspace does: the project's server names it relative to the project.
    fn named(&self, result: ServerResult) -> ServerResult {
        let (Some(project), ServerResult::CallToolResult(answer)) = (&self.project, &result) else {
            return result;
        };
        let Some((error, identity)) = crate::output::completed_failure(answer) else {
            return result;
        };
        if error.code != wire::ErrorCode::ConfigurationInvalid {
            return result;
        }
        let Some(refusal) = project.refusal(&identity) else {
            return result;
        };
        match refusal
            .mcp()
            .tool_failure(error.phase)
            .into_call_tool_result()
        {
            Ok(CallToolResponse::Complete(named)) => ServerResult::CallToolResult(named),
            _ => result,
        }
    }

    /// What one send answered, or the refusal for a server that did not
    /// answer it within `budget`, what earlier sends of the request left of the
    /// forward budget.
    ///
    /// The request goes out cancellable under the budget. When the budget
    /// ends, rmcp's `RequestHandle::await_response` cancels the request:
    /// over Streamable HTTP that closes the request's response stream, which
    /// the MCP specification makes the cancellation signal, so the server
    /// stops the request instead of answering into a dropped channel. A client that stops
    /// waiting for its own request cancels it on the server the same way.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future drops the send before its budget ends; the
    /// request's response stream closes with it.
    async fn answered(
        &self,
        peer: &Peer<RoleClient>,
        request: ClientRequest,
        budget: Duration,
    ) -> Result<Result<ServerResult, ServiceError>, RiftError> {
        let answer = match peer
            .send_cancellable_request(request, PeerRequestOptions::with_timeout(budget))
            .await
        {
            Ok(handle) => {
                // rmcp chooses the id inside the send, so it is known only once the
                // send returns; the forwarding span declared `request_id` empty to take
                // the id the server's request span carries, so the forward's records
                // share the server request's `request_id`. After a reconnect the next
                // send's id replaces the one before it.
                rift_tracing::Span::current().record("request_id", handle.id.to_string().as_str());
                rift_tracing::debug!(component = "mcp", request_id = %handle.id, "forwarded request awaiting response");
                let id = handle.id.clone();
                let result = tokio::select! {
                    biased;
                    result = handle.await_response() => result,
                    () = crate::blocking::request_ended() => {
                        let ended = CancelledNotificationParam::new(Some(id), None);
                        if let Err(error) = peer.notify_cancelled(ended).await {
                            rift_tracing::debug!(component = "mcp", %error,
                                "the server was not told that the client ended the request");
                        }
                        Err(ServiceError::Cancelled { reason: None })
                    }
                };
                rift_tracing::debug!(
                    component = "mcp",
                    is_error = result.is_err(),
                    "forwarded request completed"
                );
                result
            }
            Err(error) => Err(error),
        };
        match answer {
            Err(ServiceError::Timeout { .. }) => {
                rift_tracing::warn!(
                    component = "mcp",
                    budget = ?budget,
                    "the workspace server did not answer a forwarded request within its budget; \
                     the request is cancelled"
                );
                rift_tracing::publish_in_flight("forward budget");
                errors::mcp::forward_unanswered().waited(budget).fail()
            }
            answered => Ok(answered),
        }
    }

    /// The info advertised downstream: the upstream's mirrored
    /// advertisement once a connect succeeded, and a tools-enabled initial answer
    /// naming this binary before then. Both carry this proxy's instructions.
    fn advertised_info(&self) -> ServerConfig {
        self.lock_advertised()
            .clone()
            .unwrap_or_else(|| initial_info(&self.identity, &self.instructions))
    }

    /// Records the connected upstream's advertisement for `get_info`.
    fn mirror_advertised(&self, running: &RunningService<RoleClient, ()>) {
        let Some(peer_info) = running.peer_info() else {
            return;
        };
        *self.lock_advertised() = Some(mirrored_info(&peer_info, &self.instructions));
    }

    /// The advertised slot, recovered from a poisoned lock: the stored
    /// value is plain data, valid regardless of a panicked writer.
    fn lock_advertised(&self) -> std::sync::MutexGuard<'_, Option<ServerConfig>> {
        match self.advertised.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Maximum wait for a forwarded call using the settings read at connection time.
/// A request without a tool waits for the index and the answer grace.
#[must_use]
pub fn forward_budget(server: &ServerConfiguration, operation: &str) -> Duration {
    let times = server.timeouts;
    let tool = times
        .tool(operation)
        .map_or(0, |(_, time)| time.milliseconds());
    Duration::from_millis(times.index.milliseconds().saturating_add(tool))
        .saturating_add(FORWARD_ANSWER_GRACE)
}

/// The value `answer` reads from one upstream result, or the refusal for a
/// result of another kind than the request asked for.
fn answered_as<Value>(
    result: ServerResult,
    answer: fn(ServerResult) -> Option<Value>,
) -> Result<Value, RiftError> {
    answer(result).ok_or_else(|| {
        errors::mcp::forward_failed()
            .source(ServiceError::UnexpectedResponse)
            .error()
    })
}

/// Whether a request may reuse the slot's current upstream instead of
/// reconnecting.
///
/// `observed` is the generation whose connection failed the request, or
/// `None` when the request has not held one. A current generation that
/// differs from the observed one was connected after the observed failure,
/// so it is fresh; the observed generation itself is the connection that
/// just failed and must be replaced.
fn reuse_current(current_generation: u64, observed: Option<u64>) -> bool {
    observed != Some(current_generation)
}

/// Connects to the workspace's serving server, electing one when needed.
///
/// One adoption attempt against the recorded server first; a workspace
/// without a live server gets a detached spawn, its startup stderr
/// captured, then a poll of at most [`START_POLL_ATTEMPT_COUNT`] probes at
/// [`PRESENCE_POLL_INTERVAL`], each adoption bounded by
/// [`UPSTREAM_CONNECT_TIMEOUT`]. The poll also stops at the
/// [`START_WAIT_MAX`] deadline, so slow connect attempts shorten the
/// attempt count instead of stretching the window. Connect failures inside
/// the window keep polling. A spawned server that exits before the window
/// closes is weighed by [`StartSpawns::poll`]: while another process holds
/// the election the poll waits for that holder; once none does, a lost
/// election spawns again, at most
/// [`START_SPAWN_COUNT_MAX`](crate::spawn::START_SPAWN_COUNT_MAX) spawns in
/// all, and any other exit refuses with the server's captured stderr.
/// A changed or missing executable refuses before adoption, replacement or launch.
/// A failed launch refuses at once too.
/// When the window closes on a holder of the election without a lock document,
/// the refusal says so and the caller resends; any other exhaustion refuses with
/// the operator's next step.
///
/// A workspace inside a Git repository reads the election of its repository's
/// server, which serves every worktree: the connect names the workspace root, and
/// the server builds that worktree's service inside the initialize request. A
/// connect that outlasts [`UPSTREAM_CONNECT_TIMEOUT`] while the server builds is
/// tried again on the next poll round.
///
/// A recorded server of another identity is weighed by [`ServerStanding`].
/// One this process replaces is asked to stop first, and the spawn waits
/// until that server has released the election, so the new server never
/// opens the workspace beside the one leaving it. A stop request that failed
/// in transport decides nothing: the poll reads the election as it does after
/// an accepted one, and refuses with the identity refusal only when the window
/// closes on that same server still serving.
///
/// # Cancel safety
///
/// Dropping this future abandons the connect; a spawned server keeps
/// serving and the next attempt adopts it. A server already asked to stop
/// stops.
async fn connect_upstream_for_owner(
    root: &Path,
    owner: &SymbolNamespace,
    identity: &ProductIdentity,
    executable: &Result<ClientExecutable, RiftError>,
) -> Result<RunningService<RoleClient, ()>, RiftError> {
    connect_upstream_with(root, owner, identity, executable, |spawns, program| {
        spawn_for_owner(spawns, root, owner, program)
    })
    .await
}

/// Adopts an in-process fixture through the production poll without spawning a child.
#[cfg(test)]
pub(crate) async fn connect_serving_for_test(
    root: &Path,
    identity: &ProductIdentity,
) -> Result<RunningService<RoleClient, ()>, RiftError> {
    tokio::time::timeout(
        START_WAIT_MAX,
        connect_upstream_with(
            root,
            &SymbolNamespace::Local,
            identity,
            &ClientExecutable::current(),
            |_, _| Ok(()),
        ),
    )
    .await
    .map_err(|_| start_window_refusal(false))?
}

async fn connect_upstream_with(
    root: &Path,
    owner: &SymbolNamespace,
    identity: &ProductIdentity,
    executable: &Result<ClientExecutable, RiftError>,
    spawn: impl Fn(&mut StartSpawns<StartupCapture>, &ClientExecutable) -> Result<(), RiftError>,
) -> Result<RunningService<RoleClient, ()>, RiftError> {
    if !matches!(owner, SymbolNamespace::Local) {
        crate::storage::workspace_state_directory(root, owner)?;
    }
    let started = tokio::time::Instant::now();
    let mut closing = StartWindowClose::default();
    let mut replacement = Replacement::default();
    let presence = observed_for_owner(root, owner).await?.presence;
    let executable = executable.as_ref().map_err(Clone::clone)?;
    executable.checked()?;
    if let Some(running) =
        adopt_presence_for_owner(root, owner, presence, identity, &mut replacement).await?
    {
        return Ok(running);
    }
    // Another process holds the election without a document: a spawn now would
    // only lose the election, so the poll below waits for that server's
    // document instead. Otherwise a lost spawn race is fine - this
    // process's own spawned server finds the workspace already served, exits
    // on its own, and the poll adopts the winner once it finishes binding. A
    // spawn that cannot launch at all refuses before the poll.
    let mut spawns = StartSpawns::<StartupCapture>::behind_holder();
    let mut awaiting_release = replacement.is_asked();
    if !awaiting_release
        && !matches!(
            observed_for_owner(root, owner).await?.presence,
            ServerPresence::Starting
        )
    {
        spawn(&mut spawns, executable)?;
    }
    let mut unpublished = false;
    let mut still_serving = None;
    let mut probe_reads = None;
    let deadline = tokio::time::Instant::now() + START_WAIT_MAX;
    for _ in 0..START_POLL_ATTEMPT_COUNT {
        let observation = observed_for_owner(root, owner).await?.for_proxy();
        observation.report_change(&mut probe_reads);
        let presence = observation.presence;
        closing.rounds += 1;
        closing.presence = presence_field(&presence);
        unpublished = matches!(presence, ServerPresence::Starting);
        let election_held = presence.election_held();
        still_serving = replacement.refusal_while_serving(&presence, identity);
        executable.checked()?;
        let adopted =
            adopt_presence_for_owner(root, owner, presence, identity, &mut replacement).await?;
        // The replaced server released the election, and no other starter
        // took it: this process starts the server it replaces it with.
        if awaiting_release && !election_held {
            awaiting_release = false;
            spawn(&mut spawns, executable)?;
        }
        let election_blocked = election_held
            || (adopted.is_none()
                && spawns.can_replace_lost_child()
                && replacement_claim_blocked(root, owner).await?);
        match spawns.poll(adopted, election_blocked) {
            SpawnPollOutcome::Ready(running) => {
                closing.record_answered(started.elapsed());
                return Ok(running);
            }
            SpawnPollOutcome::Failed(capture) => {
                return Err(server_start_failed(&capture.stderr, capture.reason));
            }
            SpawnPollOutcome::ElectionUnheld => {
                spawn(&mut spawns, executable)?;
            }
            SpawnPollOutcome::Waiting => {}
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
    }
    if let Some(refusal) = still_serving {
        closing.record(started.elapsed(), &refusal);
        return Err(refusal);
    }
    let refusal = start_window_refusal(unpublished);
    closing.record(started.elapsed(), &refusal);
    Err(refusal)
}

fn spawn_for_owner(
    spawns: &mut StartSpawns<StartupCapture>,
    root: &Path,
    owner: &SymbolNamespace,
    executable: &ClientExecutable,
) -> Result<(), RiftError> {
    spawns.spawn_captured(root, executable.checked()?, owner)
}

async fn replacement_claim_blocked(
    root: &Path,
    owner: &SymbolNamespace,
) -> Result<bool, RiftError> {
    let root = root.to_path_buf();
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || {
        let state = if matches!(owner, SymbolNamespace::Local) {
            serving_state_directory(&root)
        } else {
            crate::storage::workspace_state_directory(&root, &owner)?
        };
        Ok(crate::election::election_claim_blocked(&state))
    })
    .await
    .map_err(|error| errors::mcp::proxy_task_failed().source(error).error())?
}

async fn observed_for_owner(
    root: &Path,
    owner: &SymbolNamespace,
) -> Result<ElectionObservation, RiftError> {
    if matches!(owner, SymbolNamespace::Local) {
        return observed(root).await;
    }
    let root = root.to_path_buf();
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || {
        crate::repository::accept_repository_location(&root)?;
        crate::election::observe_with_owner(&root, &owner)
    })
    .await
    .map_err(|error| errors::mcp::proxy_task_failed().source(error).error())?
}

async fn adopt_presence_for_owner(
    root: &Path,
    owner: &SymbolNamespace,
    presence: ServerPresence,
    identity: &ProductIdentity,
    replacement: &mut Replacement,
) -> Result<Option<RunningService<RoleClient, ()>>, RiftError> {
    if let ServerPresence::Serving(lock) = &presence {
        if matches!(owner, SymbolNamespace::Local)
            && let Some(recorded) = &lock.root
            && tokio::fs::canonicalize(root)
                .await
                .is_ok_and(|canonical| &canonical != recorded)
        {
            return Ok(None);
        }
        crate::election::validate_workspace_lock(root, owner, lock)?;
    }
    adopt_presence(root, presence, identity, replacement).await
}

/// What a start window last saw, logged once as the window closes: on a
/// server that answers, or beside the refusal it returns.
#[derive(Debug, Default)]
struct StartWindowClose {
    /// The poll rounds the window ran.
    rounds: u32,
    /// The workspace election's presence at the last round.
    presence: String,
}

impl StartWindowClose {
    /// Logs the window's close after `elapsed`, with the `refusal` the request gets.
    fn record(&self, elapsed: Duration, refusal: &RiftError) {
        rift_tracing::info!(
            component = "mcp",
            rounds = self.rounds,
            elapsed_ms = elapsed.as_millis(),
            presence = %self.presence,
            refusal = %refusal,
            "start window closed without a server that answers"
        );
    }

    /// Logs the window's close after `elapsed` on a server that answers: the poll rounds
    /// it ran and the workspace election's presence at the last round.
    fn record_answered(&self, elapsed: Duration) {
        rift_tracing::info!(
            component = "mcp",
            rounds = self.rounds,
            elapsed_ms = elapsed.as_millis(),
            presence = %self.presence,
            outcome = "ok",
            "start window closed with a server that answers"
        );
    }
}

/// The refusal a request gets when the start window closed without a server
/// that answers: one the caller resends while the election is held `unpublished`,
/// with no lock document, and the operator's next step otherwise.
///
/// A holder without a document is starting, builds an index offline, or serves although
/// its document was deleted. Nothing outside that process tells the three apart, so the
/// refusal names them all.
fn start_window_refusal(unpublished: bool) -> RiftError {
    if unpublished {
        return errors::mcp::start_unpublished()
            .waited(START_WAIT_MAX)
            .error();
    }
    errors::mcp::start_unreachable()
        .waited(START_WAIT_MAX)
        .error()
}

/// The refusal a request gets when the spawned server exited before it
/// published a live connection.
///
/// A recognized structured startup reason retains its registered message and action.
/// Other failures keep the existing summary, with captured standard error redacted.
fn server_start_failed(
    capture: &CapturedStream,
    reason: Option<crate::StartupFailure>,
) -> RiftError {
    if let Some(reason) = reason {
        return reason.error();
    }
    if capture.text.is_empty() {
        errors::mcp::spawn_no_output().error()
    } else {
        errors::mcp::spawn_failed()
            .stderr(capture.text.clone())
            .stderr_truncated(capture.truncated)
            .error()
    }
}

/// The recorded serving server as a live connection, when both halves hold.
///
/// A probe that names no serving server, and a recorded server that
/// refuses the connect or initialize, both answer `None`: the recorded
/// state is stale and the caller elects afresh. A server of another
/// identity answers as [`ServerStanding`] decides.
#[cfg(test)]
async fn adopt_serving(
    root: &Path,
    identity: &ProductIdentity,
    replacement: &mut Replacement,
) -> Result<Option<RunningService<RoleClient, ()>>, RiftError> {
    adopt_presence(root, probed(root).await, identity, replacement).await
}

/// One presence probe, off the async runtime.
///
/// A probe connects to the recorded port and can spend its whole connect
/// bound doing it: on Windows a connect to a port nothing listens on keeps
/// retrying until that bound passes. The probe therefore runs on the
/// blocking pool, so the start poll never holds a runtime worker for it. A
/// probe that panicked answers that the election's state could not be
/// observed.
///
/// # Cancel safety
///
/// Dropping this future abandons the answer; the probe itself finishes on
/// the blocking pool and changes nothing.
#[cfg(test)]
async fn probed(root: &Path) -> ServerPresence {
    probed_with(root, probe).await
}

/// [`probed`] with the reads that decided the presence, so the start poll
/// can log a read that failed.
///
/// # Cancel safety
///
/// Dropping this future abandons the answer; the probe itself finishes on
/// the blocking pool and changes nothing.
async fn observed(root: &Path) -> Result<ElectionObservation, RiftError> {
    let root = root.to_path_buf();
    let fallback = ElectionObservation::unobservable(&root);
    tokio::task::spawn_blocking(move || {
        crate::repository::accept_repository_location(&root)?;
        let mut observation = observe(&root);
        // After git init the folder server still holds the port until it restarts.
        if !observation.presence.election_held() {
            let folder = root.join(rift_core::constants::RIFT_STATE_DIRECTORY);
            if serving_state_directory(&root) != folder
                && matches!(
                    crate::election::probe_state_directory(&folder),
                    ServerPresence::Serving(_)
                )
            {
                observation.presence = ServerPresence::Starting;
            }
        }
        Ok(observation)
    })
    .await
    .unwrap_or(Ok(fallback))
}

/// [`probed`] over any probe, so a test can hold one probe open.
#[cfg(test)]
async fn probed_with(
    root: &Path,
    probe: impl FnOnce(&Path) -> ServerPresence + Send + 'static,
) -> ServerPresence {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || probe(&root))
        .await
        .unwrap_or(ServerPresence::Stale(StaleReason::ElectionUnobservable))
}

/// The serving server one probe found, as a live connection, under the
/// same rules as [`adopt_serving`].
///
/// Split from it so a caller that also weighs the probe's election state
/// reads both from one probe.
async fn adopt_presence(
    root: &Path,
    presence: ServerPresence,
    identity: &ProductIdentity,
    replacement: &mut Replacement,
) -> Result<Option<RunningService<RoleClient, ()>>, RiftError> {
    let lock = match presence {
        ServerPresence::Serving(lock) => *lock,
        ServerPresence::Stale(StaleReason::PortUnreachable { pid }) => {
            rift_tracing::info!(
                component = "mcp",
                pid,
                "recorded server did not answer; treating the lock as stale"
            );
            return Ok(None);
        }
        ServerPresence::Starting | ServerPresence::Stale(_) | ServerPresence::Absent => {
            return Ok(None);
        }
    };
    match ServerStanding::of(identity, &lock.identity) {
        ServerStanding::Adopt => {}
        ServerStanding::Replace => {
            replacement.replace(&lock, identity).await?;
            return Ok(None);
        }
        ServerStanding::Refuse => return Err(identity_refusal(identity, &lock)),
    }
    match connect_recorded_for_root(&lock, UPSTREAM_CONNECT_TIMEOUT, root).await {
        Ok(running) => {
            rift_tracing::info!(
                component = "mcp",
                port = lock.port,
                pid = lock.pid,
                "proxy connected to workspace server"
            );
            Ok(Some(running))
        }
        Err(failure) if failure.slug() == errors::server::read_invalid::SLUG => Err(failure),
        Err(failure) => {
            crate::request_storage_refusal(&lock, root).await?;
            rift_tracing::info!(
                component = "mcp",
                failure = %failure,
                "recorded server did not answer; treating the lock as stale"
            );
            Ok(None)
        }
    }
}

/// What a proxy does with a recorded server, by the two product identities.
///
/// Versions order by semantic-versioning precedence, which leaves build
/// metadata aside, so two builds of one version stand level. Every release
/// bumps the version, so a proxy of a new release replaces the server of the
/// one before it, while two development builds of one version never replace
/// each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServerStanding {
    /// The identities are equal: the proxy forwards to the server.
    Adopt,
    /// The server's version strictly precedes this process's: the proxy asks
    /// it to stop and starts its own.
    Replace,
    /// The server's version equals this process's from another build, or
    /// follows it: the proxy refuses, so a server is only ever displaced by
    /// a newer release.
    Refuse,
}

impl ServerStanding {
    /// How the server recording `theirs` stands against `ours`. A version
    /// either side cannot parse orders nothing, and the proxy refuses.
    fn of(ours: &ProductIdentity, theirs: &ProductIdentity) -> Self {
        if ours == theirs {
            return Self::Adopt;
        }
        let (Ok(ours), Ok(theirs)) = (
            Version::parse(&ours.version),
            Version::parse(&theirs.version),
        ) else {
            return Self::Refuse;
        };
        match theirs.cmp_precedence(&ours) {
            Ordering::Less => Self::Replace,
            Ordering::Equal | Ordering::Greater => Self::Refuse,
        }
    }
}

/// The one server a connect asked to stop, by the pid and token its lock
/// records, and whether it accepted the request.
///
/// A server mints its token when it starts, so the pair names one server:
/// a later probe that reads it again sees that server leaving, and one that
/// reads another pair sees a server started after it.
#[derive(Debug, Default)]
struct Replacement {
    /// The lock of the server this connect asked to stop.
    asked: Option<ServerLock>,
    /// Whether that server answered the stop request with acceptance. A
    /// request that failed in transport leaves it unknown: a server already
    /// stopping closes the connection as it exits.
    accepted: bool,
}

impl Replacement {
    /// Whether this connect asked a server to stop.
    const fn is_asked(&self) -> bool {
        self.asked.is_some()
    }

    /// Asks the server `lock` records to stop so this process can serve the
    /// workspace, once per connect.
    ///
    /// The server this connect already asked answers `Ok` while it leaves.
    /// A second older server is refused rather than stopped: another process
    /// of an older release started it after the replaced one left, and
    /// stopping it in turn would only race that process for the election.
    /// A stop request that failed in transport counts the server as asked:
    /// the next reading of the election decides, since a server already
    /// stopping closes the connection as it exits, which Windows reports as a
    /// reset.
    ///
    /// # Errors
    ///
    /// Returns the identity refusal for a second server, and for a server
    /// that answered the stop request with a refusal.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future abandons the request; a request the server
    /// already received still stops it.
    async fn replace(
        &mut self,
        lock: &ServerLock,
        identity: &ProductIdentity,
    ) -> Result<(), RiftError> {
        match &self.asked {
            Some(asked) if names_one_server(asked, lock) => return Ok(()),
            Some(_) => return Err(identity_refusal(identity, lock)),
            None => {}
        }
        match request_stop(lock).await {
            Ok(()) => self.accepted = true,
            Err(StopRequestFailure::Failed(failure)) => rift_tracing::warn!(
                component = "mcp",
                pid = lock.pid,
                failure = ?failure,
                "the stop request to the workspace server failed in transport; the election decides"
            ),
            Err(failure @ StopRequestFailure::Refused(_)) => {
                rift_tracing::warn!(
                    component = "mcp",
                    pid = lock.pid,
                    failure = ?failure,
                    "the workspace server did not accept the stop request"
                );
                return Err(identity_refusal(identity, lock));
            }
        }
        let server_version = lock.identity.version.as_str();
        rift_tracing::info!(
            component = "mcp",
            pid = lock.pid,
            server_version,
            version = identity.version.as_str(),
            "asked the workspace server to stop so this rift process can serve the workspace"
        );
        self.asked = Some(lock.clone());
        Ok(())
    }

    /// The identity refusal for the server this connect asked to stop, while
    /// `presence` shows it still serving and it never accepted the request.
    fn refusal_while_serving(
        &self,
        presence: &ServerPresence,
        identity: &ProductIdentity,
    ) -> Option<RiftError> {
        let (Some(asked), ServerPresence::Serving(lock)) = (&self.asked, presence) else {
            return None;
        };
        (!self.accepted && names_one_server(asked, lock)).then(|| identity_refusal(identity, lock))
    }
}

/// Whether two locks name one server: its pid and the token it minted.
fn names_one_server(asked: &ServerLock, lock: &ServerLock) -> bool {
    asked.pid == lock.pid && asked.token == lock.token
}

/// The refusal for a serving process whose build differs
/// and that this process does not replace.
fn identity_refusal(expected: &ProductIdentity, lock: &ServerLock) -> RiftError {
    errors::mcp::server_identity_mismatch()
        .pid(lock.pid)
        .server_version(&lock.identity.version)
        .version(&expected.version)
        .error()
}

/// Connects with `server/discover` to one recorded server, bounded by
/// `timeout`.
///
/// The caller passes [`UPSTREAM_CONNECT_TIMEOUT`].
#[cfg(test)]
async fn connect_recorded(
    lock: &ServerLock,
    timeout: Duration,
) -> Result<RunningService<RoleClient, ()>, RiftError> {
    connect_recorded_with_root(lock, timeout, None).await
}

async fn connect_recorded_for_root(
    lock: &ServerLock,
    timeout: Duration,
    root: &Path,
) -> Result<RunningService<RoleClient, ()>, RiftError> {
    connect_recorded_with_root(lock, timeout, Some(root)).await
}

/// A client of a proxy for `root` that forwards over `upstream`, and through the backend of
/// each registered project or profile `backends` names over its own connection, served on one
/// in-memory connection by the returned task.
#[cfg(test)]
pub(crate) async fn proxied_client(
    root: &Path,
    product: ProductIdentity,
    upstream: RunningService<RoleClient, ()>,
    backends: Vec<(&str, RunningService<RoleClient, ()>)>,
) -> Result<
    (
        RunningService<RoleClient, ()>,
        tokio::task::JoinHandle<Result<(), RiftError>>,
    ),
    Box<dyn std::error::Error + Send + Sync>,
> {
    let (client_half, connection) = proxied_connection(root, product, upstream, backends).await?;
    Ok((Box::pin(().serve(client_half)).await?, connection))
}

/// The client half of the connection [`proxied_client`] opens, for a client that picks its
/// own lifecycle.
#[cfg(test)]
pub(crate) async fn proxied_connection(
    root: &Path,
    product: ProductIdentity,
    upstream: RunningService<RoleClient, ()>,
    backends: Vec<(&str, RunningService<RoleClient, ()>)>,
) -> Result<
    (
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<Result<(), RiftError>>,
    ),
    Box<dyn std::error::Error + Send + Sync>,
> {
    async fn connected(proxy: &RiftProxy, running: RunningService<RoleClient, ()>) {
        let mut slot = proxy.upstream.lock().await;
        slot.connected = Some(Upstream {
            running,
            generation: 0,
        });
        slot.generation_next = 1;
    }

    let configuration = rift_server::load_configuration(root)?;
    let proxy = RiftProxy::with_configuration(
        root,
        product,
        OutputPolicy::All,
        &configuration.server,
        served_registrations(root, None)?,
    );
    connected(&proxy, upstream).await;
    for (name, running) in backends {
        let backend = proxy
            .backends
            .get(name)
            .or_else(|| proxy.backends.get(&identity::profile_key(name)))
            .ok_or("the configuration names the project or profile")?;
        connected(backend, running).await;
    }
    let (proxy_half, client_half) = tokio::io::duplex(64 * 1024);
    Ok((
        client_half,
        tokio::spawn(serve_connection(proxy, proxy_half)),
    ))
}

async fn connect_recorded_with_root(
    lock: &ServerLock,
    timeout: Duration,
    root: Option<&Path>,
) -> Result<RunningService<RoleClient, ()>, RiftError> {
    let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
        "http://127.0.0.1:{port}{MCP_PATH}",
        port = lock.port
    ))
    .auth_header(lock.token.clone());
    if let Some(root) = root {
        let canonical = std::fs::canonicalize(root).map_err(|error| {
            errors::mcp::proxy_initialization_failed()
                .source(error)
                .error()
        })?;
        let value = HeaderValue::from_str(&canonical.to_string_lossy()).map_err(|error| {
            errors::mcp::proxy_initialization_failed()
                .source(error)
                .error()
        })?;
        config
            .custom_headers
            .insert(HeaderName::from_static(WORKSPACE_ROOT_HEADER), value);
    }
    let client = http_client::HttpClient::new(
        // The workspace server listens on the loopback; a proxy variable must not
        // route the forwarded requests away.
        reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|source| {
                errors::mcp::proxy_initialization_failed()
                    .source(source)
                    .error()
            })?,
    );
    let admission = client.clone();
    let transport = StreamableHttpClientTransport::with_client(client, config);
    // The server strips `resultType` and the cache hints from the results of a peer
    // that opened with `initialize`; a peer that opened with `server/discover` gets each
    // result as the server answered it, and the proxy forwards it so.
    let lifecycle = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    match tokio::time::timeout(timeout, ().serve_with_lifecycle(transport, lifecycle)).await {
        Ok(Ok(running)) => Ok(running),
        Ok(Err(error)) => match admission.admission_refusal() {
            Some(refusal) => Err(workspace_limit_error(refusal)),
            None => errors::mcp::proxy_initialization_failed()
                .source(error)
                .fail(),
        },
        Err(elapsed) => errors::mcp::proxy_initialization_failed()
            .source(elapsed)
            .fail(),
    }
}

/// The answer of a tool call this proxy refused with `error`.
///
/// A call that fails for what it asks, or for the configuration of what it selects, completes
/// as a tool result with `isError`, as a server would answer it: the caller reads the reason
/// there. A proxy that cannot reach its server answers a protocol error.
fn refused_call(error: RiftError, phase: wire::ErrorPhase) -> Result<CallToolResponse, ErrorData> {
    let failure = error.mcp();
    let classified = failure.wire_error(phase);
    let asked_for = matches!(
        classified.code,
        wire::ErrorCode::ConfigurationInvalid | wire::ErrorCode::CapabilityUnavailable
    );
    if asked_for || classified.retry == wire::RetryDirective::Never {
        failure.tool_failure(phase).into_call_tool_result()
    } else {
        Err(failure.tool_error(phase))
    }
}

/// Whether a forward failure means the held upstream connection is gone.
fn transport_failed(error: &ServiceError) -> bool {
    matches!(
        error,
        ServiceError::TransportClosed | ServiceError::TransportSend(_)
    )
}

/// Whether `error` says that no server took the request: the port refused the connection, or
/// the server that serves there now refused the token of the one before it.
fn never_taken(error: &ServiceError) -> bool {
    let ServiceError::TransportSend(failure) = error else {
        return false;
    };
    match failure
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()
    {
        Some(StreamableHttpError::AuthRequired(_)) => true,
        Some(StreamableHttpError::Client(refused)) => refused.is_connect(),
        _ => false,
    }
}

/// How often one forwarded request was sent, and whether a server took it.
///
/// A request that may have reached a server gets one resend. A sibling that retires its
/// connection can close the send before it reaches that server, so such a close keeps the
/// resend. That can mean three sends, each of which can end a server if the request makes
/// it crash. [`FORWARD_SENDS_MAX`] bounds every path, including repeated sibling closes.
#[derive(Debug, Default)]
struct Resends {
    sends: u32,
    taken: bool,
}

impl Resends {
    /// Counts the send that ended with `failure`; whether the request is sent again.
    fn follow(&mut self, failure: &ServiceError, retired: bool) -> bool {
        self.sends += 1;
        if !transport_failed(failure) || self.sends >= FORWARD_SENDS_MAX {
            return false;
        }
        never_taken(failure)
            || (retired && matches!(failure, ServiceError::TransportClosed))
            || !std::mem::replace(&mut self.taken, true)
    }
}

/// The unchanged remote MCP error or registered local forwarding failure.
///
/// A refusal the server classified travels unchanged, refusal code and
/// all. A transport-shaped failure reaches here only once [`Resends`] allows
/// no further send, and names what the operator can check;
/// every other failure names what the upstream did.
fn forwarded_error(error: ServiceError) -> Result<ErrorData, RiftError> {
    match error {
        ServiceError::McpError(data) => Ok(data),
        other => errors::mcp::forward_failed().source(other).fail(),
    }
}

/// The advertisement served before the first successful upstream connect, with the
/// `instructions` the proxy built from its root.
fn initial_info(identity: &ProductIdentity, instructions: &str) -> ServerConfig {
    let mut info = ServerConfig::new(with_codex_working_folder(
        ServerCapabilities::builder()
            .enable_tools()
            .enable_tool_list_changed()
            .enable_resources()
            .enable_skills()
            .build(),
    ))
    .with_server_info(Implementation::new("rift", env!("CARGO_PKG_VERSION")))
    .with_instructions(instructions);
    info.meta = Some(crate::identity::identity_meta(identity));
    info
}

/// The upstream's negotiated facts as this proxy's own advertisement, with the
/// `instructions` the proxy built from its root: they stay the text the first answer
/// carried.
///
/// The protocol version is a starting point only: initialize re-negotiates
/// it against the downstream client. An upstream that named no
/// implementation identity falls back to this binary's own.
fn mirrored_info(peer_info: &ServerPeerInfo, instructions: &str) -> ServerConfig {
    let mut info = ServerConfig::new(with_codex_working_folder(peer_info.capabilities.clone()))
        .with_protocol_version(peer_info.protocol_version.clone())
        .with_server_info(
            peer_info
                .server_info
                .clone()
                .unwrap_or_else(|| Implementation::new("rift", env!("CARGO_PKG_VERSION"))),
        );
    info.instructions = Some(instructions.to_owned());
    info.meta.clone_from(&peer_info.meta);
    info
}

impl ServerHandler for RiftProxy {
    fn accepted_subscription_filter(
        &self,
        _requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(crate::checkout_watch::served_subscription())
    }

    /// Serves the stream here: the proxy looks at the checkouts itself, so the stream
    /// outlives a workspace server that stops while idle.
    async fn listen(&self, subscription: SubscriptionContext) -> Result<(), ErrorData> {
        let Some(streams) = subscription
            .request_context()
            .extensions
            .get::<ListenStreams>()
            .cloned()
        else {
            return Err(ErrorData::internal_error(
                "the stream was opened outside the connection that serves it",
                None,
            ));
        };
        streams.serve(subscription).await
    }

    /// Answers with this proxy's advertisement, whose instructions it built at start, so
    /// the first answer carries them before any upstream connect.
    fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::DiscoverResult, ErrorData>> {
        std::future::ready(Ok(rmcp::model::DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        )
        .with_ttl_ms(crate::output::LISTING_TTL_MS)))
    }

    async fn list_skills(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListSkillsResult, ErrorData> {
        let request = ClientRequest::ListSkillsRequest(rmcp::model::ListSkillsRequest {
            method: rmcp::model::ListSkillsRequestMethod,
            params: request,
            extensions: Extensions::default(),
        });
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("skills/list", {
            answered = self
                .forward(request, |result| match result {
                    ServerResult::ListSkillsResult(result) => Some(result),
                    _ => None,
                })
                .await;
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(SKILLS_LIST).record(
            &MCP_CLIENT_OPERATION_DURATION,
            elapsed,
            Ending::of(&answered),
        );
        answered
    }

    async fn get_skill(
        &self,
        request: rmcp::model::GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetSkillResult, ErrorData> {
        let request = ClientRequest::GetSkillRequest(rmcp::model::GetSkillRequest::new(request));
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("skills/get", {
            answered = self
                .forward(request, |result| match result {
                    ServerResult::GetSkillResult(result) => Some(result),
                    _ => None,
                })
                .await;
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(SKILLS_GET).record(
            &MCP_CLIENT_OPERATION_DURATION,
            elapsed,
            Ending::of(&answered),
        );
        answered
    }

    fn get_info(&self) -> ServerConfig {
        self.advertised_info()
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("tools/list", {
            answered = self
                .forward(list_tools_request(request), |result| match result {
                    ServerResult::ListToolsResult(result) => Some(result),
                    _ => None,
                })
                .await;
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(TOOLS_LIST).record(
            &MCP_CLIENT_OPERATION_DURATION,
            elapsed,
            Ending::of(&answered),
        );
        Ok(self.output.select_listing(answered?))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let measured = McpRequest::tool_call(&request.name);
        let phase = if request.name == crate::feedback::TOOL_NAME {
            wire::ErrorPhase::Submit
        } else {
            wire::ErrorPhase::Read
        };
        let span = rift_tracing::info_span!(
            "mcp.forward",
            component = "mcp",
            operation = "tools/call",
            request_id = rift_tracing::empty!(),
            caller_request_id = %context.id,
            tool = %request.name,
            error.type = rift_tracing::empty!()
        );
        let operation = span.clone();
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("tools/call", {
            answered = Box::pin(span.instrument(async {
                rift_tracing::debug!("tool forward started");
                // These peer calls carry publication evidence for combined reads.
                // They are unavailable to clients of the proxy's MCP connection.
                let registered: Result<_, RiftError> = match request.name.as_ref() {
                    crate::feedback::TOOL_NAME => self.forward_feedback(request).await,
                    "search_candidates" | "search_retrieval" | "search_package" => Ok(Err(
                        ErrorData::invalid_params(format!("unknown tool {}", request.name), None),
                    )),
                    // A call the route refuses never reaches a server: it completes here
                    // as a tool result with `isError`, which steers the agent to a context.
                    _ => {
                        let mut request = request;
                        let ended = context.ct.clone();
                        match self.call_route(&mut request, &context.meta).await {
                            Err(refusal) => {
                                operation.record("error.type", refusal.slug().as_str());
                                Ok(refusal.mcp().tool_failure(phase).into_call_tool_result())
                            }
                            Ok(None) => {
                                crate::blocking::answering(ended, Box::pin(self.read_call(request)))
                                    .await
                            }
                            Ok(Some(route)) => {
                                let read =
                                    CALL_ROUTE.scope(route, Box::pin(self.read_call(request)));
                                crate::blocking::answering(ended, read).await
                            }
                        }
                    }
                };
                if let Err(error) = &registered {
                    operation.record("error.type", error.slug().as_str());
                }
                let result = registered.unwrap_or_else(|error| refused_call(error, phase));
                let failed = Ending::of_tool_call(&result) != Ending::Answered;
                rift_tracing::debug!(is_error = failed, "tool forward completed");
                result
            }))
            .await;
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        measured.record(
            &MCP_CLIENT_OPERATION_DURATION,
            elapsed,
            Ending::of_tool_call(&answered),
        );
        Ok(self.selected_response(answered?))
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let request = ClientRequest::ListResourcesRequest(ListResourcesRequest {
            method: ListResourcesRequestMethod,
            params: request,
            extensions: Extensions::default(),
        });
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("resources/list", {
            answered = self
                .forward(request, |result| match result {
                    ServerResult::ListResourcesResult(result) => Some(result),
                    _ => None,
                })
                .await;
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(RESOURCES_LIST).record(
            &MCP_CLIENT_OPERATION_DURATION,
            elapsed,
            Ending::of(&answered),
        );
        answered
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let request = ClientRequest::ListResourceTemplatesRequest(ListResourceTemplatesRequest {
            method: ListResourceTemplatesRequestMethod,
            params: request,
            extensions: Extensions::default(),
        });
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("resources/templates/list", {
            answered = self
                .forward(request, |result| match result {
                    ServerResult::ListResourceTemplatesResult(result) => Some(result),
                    _ => None,
                })
                .await;
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(RESOURCE_TEMPLATES_LIST).record(
            &MCP_CLIENT_OPERATION_DURATION,
            elapsed,
            Ending::of(&answered),
        );
        answered
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("resources/read", {
            answered = self.forward_resource(request).await;
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(RESOURCES_READ).record(
            &MCP_CLIENT_OPERATION_DURATION,
            elapsed,
            Ending::of(&answered),
        );
        Ok(self.selected_resource(answered?))
    }
}

/// The `tools/list` request the proxy forwards for one page.
fn list_tools_request(page: Option<PaginatedRequestParams>) -> ClientRequest {
    ClientRequest::ListToolsRequest(ListToolsRequest {
        method: ListToolsRequestMethod,
        params: page,
        extensions: Extensions::default(),
    })
}

#[cfg(test)]
mod tests {
    use crate::failure::WireFailure as _;
    use rmcp::handler::server::tool::IntoCallToolResult as _;
    use std::any::TypeId;
    use std::net::Ipv4Addr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::time::Duration;

    use rift_protocol::lock::{ProductIdentity, SERVER_TOKEN_LENGTH, ServerLock};
    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, CreateTaskResult,
        InputRequiredResult, JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, ResourceContents,
        ServerCapabilities, ServerPeerInfo, ServerResult, Task, TaskStatus, Tool,
    };
    use rmcp::service::{
        QuitReason, RequestContext, RoleClient, RoleServer, RunningService, serve_directly,
    };
    use rmcp::transport::DynamicTransportError;
    use rmcp::{ErrorData, ServiceError};
    use serde_json::json;
    use tokio::io::AsyncBufReadExt as _;

    use super::{
        ClientExecutable, Replacement, Resends, RiftProxy, ServerStanding, StreamableHttpError,
        Upstream, UpstreamSlot, adopt_serving, connect_recorded, connect_upstream_for_owner,
        forwarded_error, identity_refusal, initial_info, mirrored_info, never_taken,
        quit_reason_result, reuse_current, serve_connection, server_start_failed,
        start_window_refusal, transport_failed,
    };
    use crate::election::{ServerPresence, StaleReason, claim};
    use crate::failure::McpErrorExt as _;
    use crate::output::OutputPolicy;
    use rift_core::CapturedStream;
    use rift_error::errors;
    use rift_protocol::error as wire;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn assert_operator_refusal(refusal: &ErrorData) {
        assert_eq!(refusal.code, crate::failure::RIFT_ERROR_CODE);
        let data: wire::ErrorData = serde_json::from_value(
            refusal
                .data
                .clone()
                .expect("registered refusal carries wire data"),
        )
        .expect("registered refusal carries the served error model");
        assert_eq!(data.code, wire::ErrorCode::InternalError);
        assert_eq!(data.retry, wire::RetryDirective::OperatorAction);
    }

    /// Checks the whole refusal of a client beside a holder without a lock document.
    fn assert_unpublished_refusal(refusal: &ErrorData) {
        assert_eq!(
            refusal.message,
            "a rift process holds this project, but 30s passed without a readable server.json, \
             the file that says how to reach its server: the process is still starting or \
             indexing, or the file was deleted; try again after a short delay; if this repeats \
             and no `rift index sync` is running, run `rift server stop` in the project folder, \
             and the next request starts a new server"
        );
        let data: wire::ErrorData = serde_json::from_value(
            refusal
                .data
                .clone()
                .expect("registered refusal carries wire data"),
        )
        .expect("registered refusal carries the served error model");
        assert_eq!(data.code, wire::ErrorCode::TemporarilyUnavailable);
        assert_eq!(data.retry, wire::RetryDirective::SameRequest);
    }

    /// One build of 0.0.11, and another build of the same version.
    const BUILD_A: &str = "0.0.11+b006b8433ba06679f06a3c7f0743d65634d32c34";
    const BUILD_B: &str = "0.0.11+71ea9ed284538bd4b5429df592afd7424e2bad13";

    fn identity(version: &str) -> ProductIdentity {
        ProductIdentity {
            version: version.to_owned(),
        }
    }

    fn test_identity() -> ProductIdentity {
        identity(BUILD_A)
    }

    /// Connects to the server that serves the `local` scope of `root`.
    async fn connect_upstream(
        root: &std::path::Path,
        identity: &ProductIdentity,
    ) -> Result<RunningService<RoleClient, ()>, rift_error::RiftError> {
        connect_upstream_for_owner(
            root,
            &rift_protocol::identity::SymbolNamespace::Local,
            identity,
            &ClientExecutable::current(),
        )
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_or_missing_program_refuses_before_the_start_poll() -> TestResult {
        for remove in [false, true] {
            let directory = tempfile::tempdir()?;
            let program = directory.path().join("rift");
            std::fs::write(&program, b"program")?;
            let executable = ClientExecutable::at(program.clone())?;
            std::fs::rename(&program, directory.path().join("previous"))?;
            let expected = if remove {
                errors::mcp::client_executable_missing::SLUG
            } else {
                std::fs::write(&program, b"updated program")?;
                errors::mcp::client_executable_changed::SLUG
            };
            let _election = claim(directory.path())?;
            let result = connect_upstream_for_owner(
                directory.path(),
                &rift_protocol::identity::SymbolNamespace::Local,
                &test_identity(),
                &Ok(executable),
            )
            .await;
            let error = result.expect_err("the executable refuses before connecting or launching");
            assert_eq!(error.slug(), expected);
        }
        Ok(())
    }

    /// Reconnecting to an existing server also needs an unchanged client executable.
    #[tokio::test]
    async fn an_updated_program_refuses_before_adopting_even_its_own_build() -> TestResult {
        let directory = tempfile::tempdir()?;
        let installed = tempfile::tempdir()?;
        let program = installed.path().join("rift");
        std::fs::write(&program, b"program")?;
        let executable = Ok(ClientExecutable::at(program.clone())?);
        std::fs::rename(&program, installed.path().join("previous"))?;
        std::fs::write(&program, b"updated program")?;
        let (_servers, served) = successors(directory.path(), 1).await?;
        let owner = rift_protocol::identity::SymbolNamespace::Local;
        let root = directory.path();
        let error = connect_upstream_for_owner(root, &owner, &test_identity(), &executable)
            .await
            .expect_err("the client must reconnect even for a matching server");
        assert_eq!(error.slug(), errors::mcp::client_executable_changed::SLUG);
        assert!(error.message().contains(&program.display().to_string()));
        let error = connect_upstream_for_owner(root, &owner, &identity("0.0.10"), &executable)
            .await
            .expect_err("a server of a newer build is not adopted");
        assert_eq!(error.slug(), errors::mcp::client_executable_changed::SLUG);
        served.abort();
        Ok(())
    }

    fn transport_send_failure() -> ServiceError {
        ServiceError::TransportSend(DynamicTransportError::from_parts(
            "probe",
            TypeId::of::<()>(),
            Box::new(std::io::Error::other("connection refused")),
        ))
    }

    fn recorded_lock(port: u16) -> ServerLock {
        ServerLock {
            port,
            token: "a".repeat(SERVER_TOKEN_LENGTH),
            pid: 4_242,
            identity: identity(BUILD_A),
            server: rift_protocol::configuration::ServerConfiguration::default(),
            root: None,
            namespace: None,
        }
    }

    /// An upstream connection built without a handshake: its transport is a
    /// duplex pipe whose other half the caller keeps alive.
    fn direct_upstream() -> (RunningService<RoleClient, ()>, tokio::io::DuplexStream) {
        let (kept_alive, transport) = tokio::io::duplex(1024);
        let running: RunningService<RoleClient, ()> = serve_directly((), transport, None);
        (running, kept_alive)
    }

    #[tokio::test]
    async fn warmup_and_request_share_one_terminal_connection_attempt() {
        let mut slot = UpstreamSlot::empty();
        let (warmup, warmup_starts) = slot.begin_connection();
        let (request, request_starts) = slot.begin_connection();
        assert!(warmup_starts);
        assert!(!request_starts);
        assert!(std::sync::Arc::ptr_eq(&warmup, &request));

        let refusal = errors::mcp::start_unreachable()
            .waited(super::START_WAIT_MAX)
            .error();
        warmup.complete(Err(refusal.clone()));
        let (warmup_result, request_result) = tokio::join!(warmup.outcome(), request.outcome());
        for result in [warmup_result, request_result] {
            let received = result.expect_err("terminal connection result must be shared");
            assert_eq!(received.slug(), refusal.slug());
            assert_eq!(received.to_string(), refusal.to_string());
        }
    }

    #[test]
    fn classified_refusals_forward_unchanged() {
        let refusal = ErrorData::new(
            rmcp::model::ErrorCode::INTERNAL_ERROR,
            "the workspace configuration failed validation",
            Some(json!({"code": "configuration_invalid", "retry": "operator_action"})),
        );
        let forwarded = forwarded_error(ServiceError::McpError(refusal.clone()))
            .expect("remote MCP errors remain unchanged");
        assert_eq!(forwarded.code, refusal.code);
        assert_eq!(forwarded.message, refusal.message);
        assert_eq!(
            forwarded.data, refusal.data,
            "the refusal's classification must survive the proxy untouched"
        );
    }

    #[test]
    fn transport_failures_map_to_internal_error_with_operator_hint() {
        for failure in [ServiceError::TransportClosed, transport_send_failure()] {
            let error = forwarded_error(failure).expect_err("transport failure is registered");
            assert_eq!(error.slug().as_str(), "rift.mcp.forward_failed");
            let forwarded = error.mcp().tool_error(wire::ErrorPhase::Read);
            assert_operator_refusal(&forwarded);
            assert!(
                forwarded.message.contains("rift server start --foreground"),
                "{}",
                forwarded.message
            );
            assert!(
                forwarded.message.contains("forwarded request"),
                "{}",
                forwarded.message
            );
        }
    }

    #[test]
    fn other_service_failures_name_the_upstream_failure() {
        let error = forwarded_error(ServiceError::UnexpectedResponse)
            .expect_err("unexpected response is registered");
        assert_eq!(error.slug().as_str(), "rift.mcp.forward_failed");
        let forwarded = error.mcp().tool_error(wire::ErrorPhase::Read);
        assert_operator_refusal(&forwarded);
        assert!(
            forwarded.message.contains("forwarded request"),
            "{}",
            forwarded.message
        );
        assert!(
            forwarded.message.contains("Unexpected response type"),
            "the upstream failure must be named: {}",
            forwarded.message
        );
    }

    #[test]
    fn transport_shapes_trigger_reconnect_and_others_do_not() {
        assert!(transport_failed(&ServiceError::TransportClosed));
        assert!(transport_failed(&transport_send_failure()));
        assert!(!transport_failed(&ServiceError::UnexpectedResponse));
        assert!(!transport_failed(&ServiceError::McpError(
            ErrorData::internal_error("probe", None)
        )));
    }

    #[test]
    fn reuse_decision_replaces_only_the_failed_generation() {
        assert!(
            reuse_current(0, None),
            "a first attempt reuses whatever is connected"
        );
        assert!(
            reuse_current(1, Some(0)),
            "a generation newer than the failed one is a finished reconnect"
        );
        assert!(
            !reuse_current(0, Some(0)),
            "the failed generation itself must be replaced"
        );
    }

    #[test]
    fn connect_attempt_failures_name_their_cause() {
        let refused = errors::mcp::proxy_initialization_failed()
            .source(rmcp::service::ClientInitializeError::Cancelled)
            .error();
        assert_eq!(
            refused.slug().as_str(),
            "rift.mcp.proxy_initialization_failed"
        );
        assert!(refused.to_string().contains("Cancelled"));
    }

    #[test]
    fn an_equal_identity_is_adopted() {
        assert_eq!(
            ServerStanding::of(&identity(BUILD_A), &identity(BUILD_A)),
            ServerStanding::Adopt
        );
    }

    #[test]
    fn an_older_version_is_replaced() {
        let ours = identity(BUILD_A);
        for theirs in [
            identity("0.0.10"),
            identity("0.0.10+b006b8433ba06679f06a3c7f0743d65634d32c34"),
            identity(
                "0.0.10+71ea9ed284538bd4b5429df592afd7424e2bad13.dirty.78008464.1790239195123456789",
            ),
        ] {
            assert_eq!(
                ServerStanding::of(&ours, &theirs),
                ServerStanding::Replace,
                "{theirs:?}"
            );
        }
    }

    /// Two builds of one version stand level whatever their commits, dirty
    /// stamps, so neither replaces the other.
    #[test]
    fn another_build_of_this_version_is_refused() {
        let ours = identity(BUILD_A);
        for theirs in [
            identity(BUILD_B),
            identity("0.0.11"),
            identity(
                "0.0.11+b006b8433ba06679f06a3c7f0743d65634d32c34.dirty.78008464.1790239195123456789",
            ),
        ] {
            assert_eq!(
                ServerStanding::of(&ours, &theirs),
                ServerStanding::Refuse,
                "{theirs:?}"
            );
        }
    }

    #[test]
    fn a_newer_version_and_an_unordered_one_are_refused() {
        let ours = identity(BUILD_A);
        for theirs in [
            identity("0.0.12"),
            identity("0.1.0+71ea9ed284538bd4b5429df592afd7424e2bad13"),
            identity("1.0.0"),
            identity("v0.0.12"),
        ] {
            assert_eq!(
                ServerStanding::of(&ours, &theirs),
                ServerStanding::Refuse,
                "{theirs:?}"
            );
        }
    }

    #[test]
    fn the_identity_refusal_names_both_identities_and_the_operator_step() {
        let expected = identity(BUILD_B);
        let refusal = identity_refusal(&expected, &recorded_lock(12_345))
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert_operator_refusal(&refusal);
        for named in [
            BUILD_A,
            BUILD_B,
            "pid 4242",
            "run `rift server stop`, which ends this project's server for every client",
            "a client of another build can then be refused",
        ] {
            assert!(refusal.message.contains(named), "{}", refusal.message);
        }
    }

    /// A recorded server answering an authorized `POST /api/stop` the way a
    /// server does, and counting the requests it accepted. Any other token is
    /// refused with `401`.
    async fn stop_counting_server(
        token: &str,
    ) -> TestResult<(u16, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)> {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let expected = format!("Bearer {token}");
        let counted = Arc::clone(&accepted);
        let router = axum::Router::new().route(
            crate::http::STOP_PATH,
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let counted = Arc::clone(&counted);
                let expected = expected.clone();
                async move {
                    let authorized = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .is_some_and(|value| value.as_bytes() == expected.as_bytes());
                    if !authorized {
                        return axum::http::StatusCode::UNAUTHORIZED;
                    }
                    counted.fetch_add(1, AtomicOrdering::SeqCst);
                    axum::http::StatusCode::ACCEPTED
                }
            }),
        );
        let served = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok((port, accepted, served))
    }

    /// A connect asks the server it replaces to stop once. Reading that server
    /// again while it leaves sends nothing, and a second server of another
    /// identity is refused rather than stopped in turn.
    #[tokio::test]
    async fn a_replacement_asks_one_server_once_and_refuses_the_next() -> TestResult {
        let (port, accepted, served) =
            stop_counting_server(&"a".repeat(SERVER_TOKEN_LENGTH)).await?;
        let newer = identity("0.0.12");
        let mut lock = recorded_lock(port);
        let mut replacement = Replacement::default();
        replacement.replace(&lock, &newer).await?;
        assert!(replacement.is_asked());
        assert_eq!(accepted.load(AtomicOrdering::SeqCst), 1);

        replacement.replace(&lock, &newer).await?;
        assert_eq!(
            accepted.load(AtomicOrdering::SeqCst),
            1,
            "the server already asked is leaving"
        );

        lock.pid = 4_243;
        lock.token = "b".repeat(SERVER_TOKEN_LENGTH);
        let refusal = replacement
            .replace(&lock, &newer)
            .await
            .expect_err("a second server of another identity must be refused")
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert!(
            refusal.message.contains("rift server stop"),
            "{}",
            refusal.message
        );
        assert_eq!(accepted.load(AtomicOrdering::SeqCst), 1);
        served.abort();
        Ok(())
    }

    #[tokio::test]
    async fn a_server_that_refuses_the_stop_request_is_refused() -> TestResult {
        let (port, accepted, served) =
            stop_counting_server(&"b".repeat(SERVER_TOKEN_LENGTH)).await?;
        let mut replacement = Replacement::default();
        let refusal = replacement
            .replace(&recorded_lock(port), &identity("0.0.12"))
            .await
            .expect_err("a server that refused the stop keeps serving")
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert!(
            refusal.message.contains("rift server stop"),
            "{}",
            refusal.message
        );
        assert!(!replacement.is_asked());
        assert_eq!(accepted.load(AtomicOrdering::SeqCst), 0);
        served.abort();
        Ok(())
    }

    /// A recorded server that resets the connection of every stop request, the way a
    /// server already stopping closes it as it exits, and keeps its port open. It counts
    /// the stop requests it reset; a presence probe connects and sends nothing, so it is
    /// not one.
    async fn stop_resetting_server()
    -> TestResult<(u16, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)> {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let reset = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reset);
        let served = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = [0_u8; 64];
                let read = tokio::io::AsyncReadExt::read(&mut stream, &mut head)
                    .await
                    .unwrap_or(0);
                if head[..read].starts_with(b"POST /api/stop") {
                    counted.fetch_add(1, AtomicOrdering::SeqCst);
                    let _ = stream.set_zero_linger();
                }
            }
        });
        Ok((port, reset, served))
    }

    /// A stop request the server resets does not decide the outcome: a server already
    /// stopping closes the connection as it exits, which Windows reports as
    /// `ConnectionReset`. The connect counts the server as asked, so its next reading
    /// of the election decides.
    #[tokio::test]
    async fn a_stop_the_server_resets_leaves_the_outcome_to_the_next_reading() -> TestResult {
        let (port, reset, served) = stop_resetting_server().await?;
        let mut replacement = Replacement::default();
        replacement
            .replace(&recorded_lock(port), &identity("0.0.12"))
            .await?;
        assert!(replacement.is_asked());
        assert_eq!(reset.load(AtomicOrdering::SeqCst), 1);
        served.abort();
        Ok(())
    }

    /// The same older server still serving once the start window closed, after it reset
    /// the stop request, is refused with the identity refusal: it never accepted the
    /// request, and the operator's step is to stop it.
    #[tokio::test]
    async fn an_older_server_still_serving_after_a_reset_stop_is_refused_at_the_window()
    -> TestResult {
        let (port, reset, served) = stop_resetting_server().await?;
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        guard.publish(&recorded_lock(port))?;

        let started = tokio::time::Instant::now();
        let root = directory.path().to_path_buf();
        let connect =
            tokio::spawn(async move { connect_upstream(&root, &identity("0.0.12")).await.err() });
        // The stop request runs on the real clock, since a paused clock would end its
        // bound before the loopback answer arrives. The start window then runs paused.
        tokio::time::timeout(Duration::from_secs(10), async {
            while reset.load(AtomicOrdering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .map_err(|_elapsed| "the connect never asked the older server to stop")?;
        tokio::time::pause();
        let refusal = connect
            .await?
            .ok_or("an older server that still serves must be refused")?
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert!(
            started.elapsed() >= crate::spawn::START_WAIT_MAX,
            "the refusal waits out the start window: {:?}",
            started.elapsed()
        );
        assert!(
            refusal
                .message
                .contains("workspace server identity differs from this rift process"),
            "{}",
            refusal.message
        );
        assert!(refusal.message.contains(BUILD_A), "{}", refusal.message);
        assert_eq!(
            reset.load(AtomicOrdering::SeqCst),
            1,
            "the server is asked to stop once"
        );
        served.abort();
        drop(guard);
        Ok(())
    }

    /// Adoption asks an older recorded server to stop and answers nothing to
    /// adopt, and refuses a newer one without asking it anything.
    #[tokio::test]
    async fn adopt_replaces_an_older_server_and_refuses_a_newer_one() -> TestResult {
        let (port, accepted, served) =
            stop_counting_server(&"a".repeat(SERVER_TOKEN_LENGTH)).await?;
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        guard.publish(&recorded_lock(port))?;

        let newer_proxy = identity("0.0.12");
        let mut replacement = Replacement::default();
        let adopted = adopt_serving(directory.path(), &newer_proxy, &mut replacement).await?;
        assert!(adopted.is_none(), "a replaced server is never adopted");
        assert!(replacement.is_asked());
        assert_eq!(accepted.load(AtomicOrdering::SeqCst), 1);

        let older_proxy = identity("0.0.10");
        let refusal = adopt_serving(directory.path(), &older_proxy, &mut Replacement::default())
            .await
            .expect_err("a newer server must be refused")
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert!(refusal.message.contains(BUILD_A), "{}", refusal.message);
        assert_eq!(
            accepted.load(AtomicOrdering::SeqCst),
            1,
            "a newer server is never asked to stop"
        );
        served.abort();
        drop(guard);
        Ok(())
    }

    #[test]
    fn unavailable_refusal_names_the_window_without_a_shell_command_the_caller_cannot_run() {
        let refusal = start_window_refusal(false)
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert_operator_refusal(&refusal);
        assert!(refusal.message.contains("30s"), "{}", refusal.message);
        assert!(
            refusal.message.contains("operator action"),
            "{}",
            refusal.message
        );
        assert!(
            !refusal.message.contains('`'),
            "the caller has no shell to run a command in: {}",
            refusal.message
        );
    }

    #[test]
    fn server_start_failed_preserves_registered_port_reasons() {
        let capture = CapturedStream {
            text: "startup output must stay private".to_owned(),
            ..CapturedStream::default()
        };
        let reasons = [
            errors::mcp::http_port_in_use().port(39123_u16).error(),
            errors::mcp::http_ports_exhausted()
                .port_min(39123_u16)
                .port_max(39124_u16)
                .error(),
        ];
        for original in reasons {
            let reason = crate::StartupFailure::of(&original).expect("registered startup reason");
            let encoded = serde_json::to_string(&reason).expect("structured reason");
            let decoded = serde_json::from_str(&encoded).expect("typed reason");
            let reported = server_start_failed(&capture, Some(decoded));
            assert_eq!(reported.slug(), original.slug());
            assert_eq!(reported.message(), original.message());
            assert_eq!(reported.action(), original.action());
            assert!(!reported.to_string().contains(&capture.text));
        }
        assert!(crate::StartupFailure::of(&errors::mcp::spawn_no_output().error()).is_none());
    }

    #[test]
    fn server_start_failed_names_empty_standard_error() {
        let refusal = server_start_failed(&CapturedStream::default(), None)
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert!(
            refusal.message.contains("wrote no standard error"),
            "{}",
            refusal.message
        );
        let data: wire::ErrorData = serde_json::from_value(
            refusal
                .data
                .clone()
                .expect("wire failure data must be present"),
        )
        .expect("wire failure data must match schema");
        assert_eq!(data.code, wire::ErrorCode::TemporarilyUnavailable);
        assert_eq!(data.retry, wire::RetryDirective::SameRequest);
    }

    #[test]
    fn server_start_failed_redacts_captured_stderr() {
        let capture = CapturedStream {
            text: "panicked at src/main.rs:1".to_owned(),
            captured_bytes: 26,
            total_bytes: 26,
            truncated: false,
        };
        let registered = errors::mcp::spawn_failed()
            .stderr(capture.text.clone())
            .stderr_truncated(capture.truncated)
            .error();
        assert!(
            registered
                .context()
                .any(|(key, value)| { key == "stderr" && value == "[redacted]" })
        );
        assert!(
            registered.to_string().contains("[redacted]")
                && !registered.to_string().contains(&capture.text)
        );
        let refusal = server_start_failed(&capture, None)
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert!(
            refusal.message.contains("[redacted]"),
            "{}",
            refusal.message
        );
        assert!(!refusal.message.contains(&capture.text));
        let data: wire::ErrorData = serde_json::from_value(
            refusal
                .data
                .clone()
                .expect("wire failure data must be present"),
        )
        .expect("wire failure data must match schema");
        assert_eq!(data.code, wire::ErrorCode::TemporarilyUnavailable);
        assert_eq!(data.retry, wire::RetryDirective::SameRequest);
        assert!(
            !refusal.message.contains('`'),
            "the caller has no shell to run a command in: {}",
            refusal.message
        );
    }

    #[test]
    fn server_start_failed_names_truncation_when_the_capture_was_cut_short() {
        let capture = CapturedStream {
            text: "panicked at src/main.rs:1".to_owned(),
            captured_bytes: 26,
            total_bytes: 9_000,
            truncated: true,
        };
        let refusal = server_start_failed(&capture, None)
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert!(
            refusal.message.contains("stderr_truncated true"),
            "a truncated capture must say so: {}",
            refusal.message
        );
    }

    #[test]
    fn initial_advertisement_names_rift_and_enables_tools() {
        let info = initial_info(&test_identity(), "local instructions");
        assert_eq!(info.server_info.name, "rift");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
        assert!(info.capabilities.tools.is_some());
        assert_eq!(
            serde_json::to_value(&info.capabilities).unwrap_or_default()["experimental"],
            json!({"codex/sandbox-state-meta": {}}),
            "Codex sends its working folder only to a server that declares its sandbox state"
        );
        assert_eq!(info.instructions.as_deref(), Some("local instructions"));
    }

    /// The context string of a call routes every request the call forwards through the
    /// proxy that resolved it to the worktree it names; a request outside a call, or one a
    /// registered project's proxy forwards, carries no route.
    #[tokio::test]
    async fn a_call_context_routes_its_forwarded_requests_to_the_worktree_it_names() -> TestResult {
        use super::{CALL_ROUTE, CallToolRequest, ClientRequest, WorktreeRoute};
        use rmcp::model::GetExtensions as _;

        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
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
        let agent = agent.canonicalize()?;
        let proxy = RiftProxy::new(&main, test_identity(), OutputPolicy::default());
        let no_meta = serde_json::Map::new();
        let call = |context: &str| {
            CallToolRequestParams::new("symbols").with_arguments(
                json!({"symbol": "rift://symbol/rust/app#load", "context": context})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let forwarded = || {
            ClientRequest::CallToolRequest(CallToolRequest::new(CallToolRequestParams::new(
                "symbols",
            )))
        };

        let route = proxy
            .call_route(&mut call("worktree=agent-a"), &no_meta)
            .await?
            .ok_or("a context string names a route")?;
        assert_eq!(route.route, WorktreeRoute::for_root(&agent)?);
        for path in [&agent, &agent.join("lib.rs")] {
            let by_path = proxy
                .call_route(&mut call(&format!("worktree={}", path.display())), &no_meta)
                .await?
                .ok_or("a path context names a route")?;
            assert_eq!(by_path.route, route.route);
        }
        let routed = CALL_ROUTE
            .scope(route.clone(), async { proxy.routed(forwarded()) })
            .await?;
        assert_eq!(
            routed.extensions().get::<WorktreeRoute>(),
            Some(&WorktreeRoute::for_root(&agent)?)
        );
        let mut project = proxy.clone();
        project.root = Arc::from(linked_parent.path());
        let unrouted = CALL_ROUTE
            .scope(route, async { project.routed(forwarded()) })
            .await?;
        assert_eq!(unrouted.extensions().get::<WorktreeRoute>(), None);
        assert_eq!(
            proxy
                .routed(forwarded())?
                .extensions()
                .get::<WorktreeRoute>(),
            None
        );

        let main_route = proxy
            .call_route(&mut call("worktree=."), &no_meta)
            .await?
            .ok_or("a context string names a route")?;
        assert_eq!(main_route.route, WorktreeRoute::for_root(&main)?);
        let unknown = proxy
            .call_route(&mut call("worktree=agent-b"), &no_meta)
            .await
            .err()
            .ok_or("an unknown worktree is refused")?;
        assert_eq!(
            unknown.slug().as_str(),
            "rift.server.context_worktree_unknown"
        );
        Ok(())
    }

    /// A Codex call without context reads the worktree that holds the working folder Codex
    /// sends, from its sandbox state or else from its turn metadata, through a symlinked
    /// spelling of the folder; an explicit context wins, and a folder outside every checkout
    /// leaves the call to the required-context refusal.
    #[tokio::test]
    async fn a_codex_call_without_context_reads_the_worktree_of_its_working_folder() -> TestResult {
        use super::WorktreeRoute;

        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?.join("main");
        std::fs::create_dir(&main)?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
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
        let alias = directory.path().join("example project");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&main, &alias)?;
        #[cfg(not(unix))]
        let alias = main.clone();
        let typed = alias.join(".claude/worktrees/agent-a");
        let sandbox_cwd = reqwest::Url::from_directory_path(&typed)
            .map_err(|()| "an absolute folder is a file URI")?
            .to_string();
        let sandbox_state = |cwd: &str| {
            json!({"codex/sandbox-state-meta": {"sandboxCwd": cwd}})
                .as_object()
                .cloned()
                .unwrap_or_default()
        };
        let turn_metadata = json!({"x-codex-turn-metadata": {"workspaces": {
            typed.display().to_string(): {"has_changes": false},
        }}})
        .as_object()
        .cloned()
        .unwrap_or_default();
        let proxy = RiftProxy::new(&main, test_identity(), OutputPolicy::default());
        let call = |context: Option<&str>| {
            let mut arguments = json!({"symbol": "rift://symbol/rust/app#load"});
            if let Some(context) = context {
                arguments["context"] = json!(context);
            }
            CallToolRequestParams::new("symbols")
                .with_arguments(arguments.as_object().cloned().unwrap_or_default())
        };
        let agent_route = WorktreeRoute::for_root(&agent)?;

        for meta in [sandbox_state(&sandbox_cwd), turn_metadata] {
            let mut request = call(None);
            let route = proxy
                .call_route(&mut request, &meta)
                .await?
                .ok_or("the working folder names a route")?;
            assert_eq!(route.route, agent_route, "{meta:?}");
            let context = request
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get("context"))
                .and_then(serde_json::Value::as_str)
                .ok_or("the call carries the context it read")?;
            let resolved = crate::context::resolve_context(
                &main,
                &rift_protocol::context::ReadContext::parse(context)?,
            )?;
            assert_eq!(resolved.context().value(), "worktree=agent-a");
        }

        let explicit = proxy
            .call_route(&mut call(Some("worktree=.")), &sandbox_state(&sandbox_cwd))
            .await?
            .ok_or("an explicit context names a route")?;
        assert_eq!(explicit.route, WorktreeRoute::for_root(&main)?);

        let outside = tempfile::tempdir()?;
        let outside_cwd = reqwest::Url::from_directory_path(outside.path())
            .map_err(|()| "an absolute folder is a file URI")?
            .to_string();
        let refused = proxy
            .call_route(&mut call(None), &sandbox_state(&outside_cwd))
            .await
            .err()
            .ok_or("a folder outside every checkout is ignored")?;
        assert_eq!(refused.slug().as_str(), "rift.server.context_required");
        Ok(())
    }

    /// With one checkout a call without context reads it; once a linked worktree exists the
    /// same call is refused with one row per worktree, by Git worktree name and absolute
    /// folder, and so is a change without sides.
    #[tokio::test]
    async fn a_call_without_context_names_every_worktree_once_there_are_two() -> TestResult {
        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
        let proxy = RiftProxy::new(&main, test_identity(), OutputPolicy::default());
        let no_meta = serde_json::Map::new();
        let call = |tool: &'static str| {
            CallToolRequestParams::new(tool).with_arguments(
                json!({"symbol": "rift://symbol/rust/app#load"})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        for tool in ["symbols", "change"] {
            let route = proxy.call_route(&mut call(tool), &no_meta).await?;
            assert!(route.is_none(), "{tool}");
        }

        let linked_parent = tempfile::tempdir()?;
        let agent = linked_parent.path().join("agent-a");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/toml-errors",
                agent.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        let agent = agent.canonicalize()?;
        let refused = proxy
            .call_route(&mut call("symbols"), &no_meta)
            .await
            .err()
            .ok_or("a call without context is refused")?;
        assert_eq!(refused.slug().as_str(), "rift.server.context_required");
        let main_folder = rift_history::fixture::printed_folder(&main);
        let agent_folder = rift_history::fixture::printed_folder(&agent);
        let width = main_folder.len().max(agent_folder.len());
        assert_eq!(
            refused.message(),
            format!(
                "context is required: this repository has several worktrees. Pass the context \
                 of the worktree whose folder holds your working directory:\n\n\
                 context: worktree=.        | {main_folder:<width$}  | main\n\
                 context: worktree=agent-a  | {agent_folder:<width$}  | feat/toml-errors"
            )
        );
        let change = proxy
            .call_route(&mut call("change"), &no_meta)
            .await
            .err()
            .ok_or("a change without sides is refused")?;
        assert_eq!(change.slug().as_str(), "rift.server.context_required");
        assert_eq!(change.message(), refused.message());
        Ok(())
    }

    /// A repository on the branch `main` with one linked worktree `agent-a` on `feat/agent`,
    /// as the folder that keeps both alive and the two roots.
    fn two_checkouts() -> TestResult<(tempfile::TempDir, std::path::PathBuf, std::path::PathBuf)> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?.join("main");
        std::fs::create_dir(&main)?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
        let agent = main.join(".claude/worktrees/agent-a");
        let folder = agent.to_str().ok_or("temporary path is UTF-8")?;
        rift_history::fixture::git(
            &main,
            &["worktree", "add", "-q", "-b", "feat/agent", folder, "HEAD"],
        );
        Ok((directory, main, agent))
    }

    /// The call of `tool` with `arguments`, as a client sends it.
    fn tool_call(tool: &'static str, arguments: &serde_json::Value) -> CallToolRequestParams {
        CallToolRequestParams::new(tool)
            .with_arguments(arguments.as_object().cloned().unwrap_or_default())
    }

    /// With two checkouts a call that reads what each worktree has for itself names its
    /// worktree: live files, staged files and `HEAD`. A branch reads the same commit in each.
    /// Every tool follows this rule, and so does each side of a change.
    #[tokio::test]
    async fn a_call_names_its_worktree_unless_each_one_reads_the_same() -> TestResult {
        use super::WorktreeRoute;

        let (_directory, main, agent) = two_checkouts()?;
        let proxy = RiftProxy::new(&main, test_identity(), OutputPolicy::default());
        let no_meta = serde_json::Map::new();
        let mut refused = Vec::new();
        for tool in ["edges", "flows", "search", "sources", "symbols"] {
            for context in [
                "",
                "revision=HEAD",
                "revision=HEAD~1",
                "revision=@",
                "staged=true",
            ] {
                refused.push((tool, json!({"context": context})));
            }
            for (context, folder) in [
                ("revision=main", &main),
                ("worktree=agent-a&revision=HEAD", &agent),
            ] {
                let route = proxy
                    .call_route(&mut tool_call(tool, &json!({"context": context})), &no_meta)
                    .await?
                    .ok_or("a context string names a route")?;
                let expected = WorktreeRoute::for_root(folder)?;
                assert_eq!(route.route, expected, "{tool} {context}");
            }
        }
        for sides in [
            json!({"from": "revision=main"}),
            json!({"from": "worktree=."}),
            json!({"from": "worktree=.", "to": "revision=HEAD"}),
            json!({"from": "staged=true", "to": "worktree=."}),
        ] {
            refused.push(("change", sides));
        }
        for (tool, arguments) in refused {
            let refusal = proxy
                .call_route(&mut tool_call(tool, &arguments), &no_meta)
                .await
                .err()
                .ok_or_else(|| format!("{tool} {arguments} names no worktree"))?;
            assert_eq!(
                refusal.slug().as_str(),
                "rift.server.context_required",
                "{tool} {arguments}"
            );
        }
        // The worktree whose live files a change compares answers it, `to` before `from`.
        for (named, folder) in [
            (
                json!({"from": "worktree=.&revision=HEAD", "to": "worktree=agent-a"}),
                Some(&agent),
            ),
            (
                json!({"from": "revision=main", "to": "worktree=agent-a"}),
                Some(&agent),
            ),
            (
                json!({"from": "worktree=agent-a", "to": "revision=main"}),
                Some(&agent),
            ),
            (
                json!({"from": "worktree=.", "to": "worktree=agent-a"}),
                Some(&agent),
            ),
            (
                json!({"from": "worktree=agent-a", "to": "worktree=."}),
                Some(&main),
            ),
            (
                json!({
                    "from": "worktree=agent-a&revision=HEAD",
                    "to": "worktree=agent-a&staged=true",
                }),
                Some(&agent),
            ),
            (
                json!({"from": "revision=main", "to": "revision=feat/agent"}),
                Some(&main),
            ),
        ] {
            let mut request = tool_call("change", &named);
            let route = proxy.call_route(&mut request, &no_meta).await?;
            let expected = folder
                .map(|root| WorktreeRoute::for_root(root))
                .transpose()?;
            assert_eq!(route.map(|route| route.route), expected, "{named}");
            assert_eq!(request.arguments.as_ref(), named.as_object());
        }
        Ok(())
    }

    /// The working folder Codex sends stands for the worktree of each context that needs one
    /// and names none, and keeps its revision; a branch stays as it is.
    #[tokio::test]
    async fn a_codex_folder_names_the_worktree_of_each_context_that_needs_one() -> TestResult {
        let (_directory, main, agent) = two_checkouts()?;
        let cwd = reqwest::Url::from_directory_path(&agent)
            .map_err(|()| "an absolute folder is a file URI")?
            .to_string();
        let meta = json!({"codex/sandbox-state-meta": {"sandboxCwd": cwd}})
            .as_object()
            .cloned()
            .unwrap_or_default();
        let proxy = RiftProxy::new(&main, test_identity(), OutputPolicy::default());
        for (tool, written, read) in [
            (
                "symbols",
                json!({"context": "revision=HEAD"}),
                vec![("context", "worktree=agent-a&revision=HEAD")],
            ),
            (
                "symbols",
                json!({"context": "revision=main"}),
                vec![("context", "worktree=.&revision=main")],
            ),
            (
                "symbols",
                json!({"context": "staged=true"}),
                vec![("context", "worktree=agent-a&staged=true")],
            ),
            (
                "search",
                json!({"context": "package=pkg:cargo/serde@1.0.228"}),
                vec![(
                    "context",
                    "worktree=agent-a&package=pkg:cargo/serde@1.0.228",
                )],
            ),
            (
                "symbols",
                json!({"context": "package=pkg:cargo/serde@1.0.228"}),
                vec![("context", "worktree=.&package=pkg:cargo/serde@1.0.228")],
            ),
            (
                "change",
                json!({}),
                vec![("from", "worktree=agent-a"), ("to", "worktree=agent-a")],
            ),
            (
                "change",
                json!({"from": "revision=HEAD", "to": "revision=main"}),
                vec![
                    ("from", "worktree=agent-a&revision=HEAD"),
                    ("to", "worktree=.&revision=main"),
                ],
            ),
        ] {
            let mut request = tool_call(tool, &written);
            let _route = proxy.call_route(&mut request, &meta).await?;
            let arguments = request.arguments.ok_or("the call keeps its arguments")?;
            for (argument, value) in read {
                let context = arguments[argument].as_str().ok_or("a context string")?;
                let resolved = crate::context::resolve_context(
                    &main,
                    &rift_protocol::context::ReadContext::parse(context)?,
                )?;
                assert_eq!(resolved.context().value(), value, "{tool} {written}");
            }
        }
        Ok(())
    }

    /// Addresses use the same worktree list as their call. The next call sees an edit
    /// made after the first route was selected.
    #[tokio::test]
    async fn a_source_uses_the_worktrees_of_its_call() -> TestResult {
        let (_directory, main, agent) = two_checkouts()?;
        let proxy = RiftProxy::new(&main, test_identity(), OutputPolicy::All);
        let meta = serde_json::Map::new();
        let mut request = tool_call("sources", &json!({"context": "worktree=agent-a"}));
        let route = proxy
            .call_route(&mut request, &meta)
            .await?
            .ok_or("route")?;
        let address = rift_protocol::identity::SourceAddress::parse(
            "rift://source?namespace=local&worktree=agent-a&path=lib.rs",
        )?;
        let git = rift_history::Repository::open(&agent)?;
        std::fs::write(
            git.administrative_directory().join("HEAD"),
            format!("{}\n", "0".repeat(40)),
        )?;
        super::CALL_ROUTE
            .scope(route, async {
                let mut checkouts = super::call_checkouts();
                crate::context::accept_address(
                    &mut checkouts,
                    &agent,
                    request.arguments.as_ref(),
                    &address,
                )?;
                assert_eq!(
                    checkouts
                        .served(&agent)
                        .map(rift_protocol::context::Worktree::as_str),
                    Some("agent-a")
                );
                Ok::<_, rift_error::RiftError>(())
            })
            .await?;
        let error = proxy
            .call_route(&mut request, &meta)
            .await
            .expect_err("changed HEAD");
        assert_eq!(error.slug(), errors::history::storage::SLUG);
        Ok(())
    }

    /// Removing the client's checkout leaves the repository addressable through every
    /// explicit context. A default read names the removed checkout and lists the others (#2035).
    #[tokio::test]
    async fn a_removed_client_checkout_keeps_explicit_context_routes() -> TestResult {
        let (_directory, main, agent) = two_checkouts()?;
        let proxy = RiftProxy::new(&agent, test_identity(), OutputPolicy::All);
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "remove",
                "--force",
                agent.to_str().ok_or("path")?,
            ],
        );
        let meta = serde_json::Map::new();
        for tool in ["symbols", "sources", "edges", "flows", "search", "change"] {
            for context in ["worktree=.", "revision=main"] {
                let arguments = if tool == "change" {
                    json!({"from": context, "to": "worktree=."})
                } else {
                    json!({"context": context})
                };
                let route = proxy
                    .call_route(&mut tool_call(tool, &arguments), &meta)
                    .await?
                    .ok_or("explicit context route")?;
                assert_eq!(route.route.root(), Some(main.as_path()));
            }
            let mut unnamed = tool_call(tool, &json!({}));
            let error = proxy
                .call_route(&mut unnamed, &meta)
                .await
                .expect_err("the default checkout has been removed");
            assert_eq!(error.slug(), errors::server::context_worktree_unknown::SLUG);
            let text = error.to_string();
            assert!(text.contains("agent-a"), "{text}");
            assert!(text.contains("context: worktree=."), "{text}");
        }
        let mut commits = tool_call(
            "change",
            &json!({"from": "revision=main", "to": "revision=main"}),
        );
        let route = proxy
            .call_route(&mut commits, &meta)
            .await?
            .ok_or("commit route")?;
        assert_eq!(route.route.root(), Some(main.as_path()));
        let mut removed = tool_call("symbols", &json!({"context": "worktree=agent-a"}));
        let error = proxy
            .call_route(&mut removed, &meta)
            .await
            .expect_err("removed checkout");
        assert_eq!(error.slug(), errors::server::context_worktree_unknown::SLUG);
        Ok(())
    }

    /// Reconnecting while the client folder is gone must not change its later default
    /// resource reads. Discovery remains available while that folder is gone (#2035).
    #[tokio::test]
    async fn a_reconnected_client_reads_its_restored_worktree() -> TestResult {
        let (_directory, main, agent) = two_checkouts()?;
        crate::server::hermetic_workspace(&main, "")?;
        rift_history::fixture::commit_all(&main, "configure workspace");
        let identity = crate::identity::product_identity(crate::BuildCheckout::Unversioned).await?;
        let proxy = RiftProxy::new(&agent, identity, OutputPolicy::All);
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "remove",
                "--force",
                agent.to_str().ok_or("worktree path")?,
            ],
        );
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = crate::serve_repository_elected(
            crate::repository::repository_serving(&main).ok_or("repository")?,
            shutdown.clone(),
            rift_index::WorkspaceIndexLimits::default(),
            crate::TokenCheck::Skipped,
            crate::BuildCheckout::Unversioned,
        )
        .await?;
        // No connection exists until after removal: start_connection chooses main.
        let (peer, generation) = proxy.leased_peer(None).await?;
        proxy
            .forward(super::list_tools_request(None), |_| Some(()))
            .await?;
        let resources = super::ClientRequest::ListResourcesRequest(
            rmcp::model::RequestOptionalParam::default(),
        );
        proxy.forward(resources, |_| Some(())).await?;
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                agent.to_str().ok_or("worktree path")?,
                "HEAD",
            ],
        );
        std::fs::write(agent.join("restored.md"), "# Restored worktree\n")?;
        let answer = proxy
            .forward_resource(ReadResourceRequestParams::new(crate::resource::MAP_URI))
            .await?;
        let ReadResourceResponse::Complete(answer) = answer else {
            return Err("a map read completes".into());
        };
        let body = answer
            .contents
            .iter()
            .find_map(|content| match content {
                ResourceContents::TextResourceContents {
                    text, mime_type, ..
                } if mime_type.as_deref() == Some("application/json") => Some(text),
                _ => None,
            })
            .ok_or("map JSON")?;
        let map: rift_protocol::map::WorkspaceMap = serde_json::from_str(body)?;
        assert!(
            map.docs.iter().any(|path| path.0 == "restored.md"),
            "{map:?}"
        );
        assert_eq!(proxy.leased_peer(None).await?.1, generation);
        drop(peer);
        if let Some(upstream) = proxy.upstream.lock().await.connected.take() {
            upstream.running.cancel().await?;
        }
        shutdown.cancel();
        let (guard, _, stopped) = server.stopped(Duration::from_secs(10)).await;
        stopped?;
        drop(guard);
        Ok(())
    }

    /// A profile missing before connection startup keeps its missing-folder refusal.
    #[tokio::test]
    async fn a_profile_missing_at_proxy_start_keeps_its_folder_refusal() -> TestResult {
        let (_directory, main, _agent) = two_checkouts()?;
        let project = tempfile::tempdir()?;
        let root = project.path().canonicalize()?;
        let docs = root.join("docs");
        std::fs::create_dir(&docs)?;
        std::fs::write(root.join("rift.toml"), "[profiles.docs]\nroot = 'docs'\n")?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "add project configuration");
        let mut projects = rift_protocol::configuration::ProjectsConfiguration::default();
        projects.insert("web".to_owned(), root.to_string_lossy().into_owned());
        let configuration = rift_server::load_configuration(&main)?;
        let registrations = super::projects::Registrations::accept(&main, &projects, &[], None)?
            .with_profiles(&main, &configuration)?;
        // Registrations were accepted, but the profile is already gone when connections start.
        std::fs::rename(&docs, root.join("parked"))?;
        let proxy = RiftProxy::with_configuration(
            &main,
            test_identity(),
            OutputPolicy::All,
            &configuration.server,
            registrations,
        );
        let key = super::identity::project_profile_key("web", "docs");
        let backend = &proxy.backends[&key];
        let context = rift_protocol::context::ReadContext::default();
        let expected = crate::context::resolve_context(&docs, &context)
            .expect_err("the profile folder is missing");
        let start = backend.context_start(&context).await?;
        let actual = crate::context::resolve_context(&start, &context)
            .expect_err("the missing profile keeps its folder refusal");
        assert_eq!(actual.slug(), expected.slug());
        assert!(
            actual.to_string().contains("canonicalize workspace root"),
            "{actual}"
        );
        Ok(())
    }

    /// Projects and profiles share one repository open and worktree listing at startup.
    #[test]
    fn registrations_discover_each_repository_once() -> TestResult {
        let (_directory, main, agent) = two_checkouts()?;
        let mut repositories = super::ConnectionRepositories::default();
        let mut roots = vec![main.clone(), agent];
        for number in 0..48 {
            let root = main.join(format!(".claude/worktrees/checkout-{number}"));
            rift_history::fixture::git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    root.to_str().ok_or("worktree path")?,
                    "HEAD",
                ],
            );
            roots.push(root);
        }
        for root in roots {
            for name in ["docs", "web", "api"] {
                let profile = root.join(name);
                std::fs::create_dir(&profile)?;
                let repository = repositories.of(&profile).ok_or("repository identity")?;
                assert_eq!(repository.relative, std::path::Path::new(name));
            }
        }
        assert_eq!(repositories.discoveries, 1);
        assert_eq!(repositories.checkouts.len(), 50);
        Ok(())
    }

    #[test]
    fn a_removed_worktree_is_named_by_a_bounded_part_of_its_name() {
        let repository = super::ConnectionRepository {
            common: std::path::PathBuf::from("no-repository"),
            relative: std::path::PathBuf::new(),
            worktree: rift_protocol::context::Worktree::Name("a".repeat(250)),
        };
        let shown = format!("There is no worktree {}... in this", "a".repeat(200));
        let error = repository.missing();
        assert!(error.message().starts_with(&shown), "{error}");
    }

    /// A registered folder that disappears is refused before context resolution or a
    /// server connection, with its name and path; restoring it restores the route (#2019).
    #[tokio::test]
    async fn a_missing_registered_folder_is_named_before_any_forward() -> TestResult {
        use futures_util::FutureExt as _;
        use rift_protocol::identity::SourceAddress;

        let directory = tempfile::tempdir()?;
        let primary = directory.path().join("primary");
        let project = directory.path().join("web");
        std::fs::create_dir(&primary)?;
        std::fs::create_dir_all(project.join("docs"))?;
        std::fs::write(
            project.join("rift.toml"),
            "[profiles.docs]\nroot = 'docs'\n",
        )?;
        let mut projects = rift_protocol::configuration::ProjectsConfiguration::default();
        projects.insert("web".to_owned(), "../web".to_owned());
        let configuration = rift_server::load_configuration(&primary)?;
        let registrations = super::projects::Registrations::accept(&primary, &projects, &[], None)?
            .with_profiles(&primary, &configuration)?;
        let proxy = RiftProxy::with_configuration(
            &primary,
            test_identity(),
            OutputPolicy::All,
            &configuration.server,
            registrations,
        );
        let no_meta = serde_json::Map::new();
        let call = |tool| tool_call(tool, &json!({"context": "project=web"}));
        proxy.call_route(&mut call("symbols"), &no_meta).await?;
        let parked = directory.path().join("parked");
        let absolute = rift_core::without_verbatim_prefix(&project.canonicalize()?)
            .display()
            .to_string();
        std::fs::rename(&project, &parked)?;
        let named = |error: &rift_error::RiftError| {
            assert_eq!(error.slug(), errors::core::configuration_invalid::SLUG);
            let text = error.to_string();
            for detail in ["web", "../web", "rift.toml", "does not exist", &absolute] {
                assert!(text.contains(detail), "{text}");
            }
        };
        for tool in ["symbols", "sources", "edges", "flows", "search", "change"] {
            let mut request = if tool == "change" {
                tool_call(tool, &json!({"from": "project=web"}))
            } else {
                call(tool)
            };
            let error = proxy
                .call_route(&mut request, &no_meta)
                .await
                .expect_err("the missing registered folder is refused");
            named(&error);
        }
        let source = SourceAddress::parse("rift://source?namespace=local&project=web&path=lib.rs")?;
        for tool in ["symbols", "sources", "edges", "flows"] {
            let request = tool_call(tool, &json!({"source": source.as_str()}));
            let error = proxy
                .source_selected_backend(&request, Some(&source))
                .expect_err("source selection preserves the configuration refusal");
            named(&error);
        }
        for key in ["web", "web:docs"] {
            let backend = &proxy.backends[key];
            // A connected upstream that waits forever makes forwarding observable as Pending.
            // The folder refusal must be ready before the request can reach it.
            let (running, _kept_alive) = direct_upstream();
            backend.upstream.lock().await.connected = Some(Upstream {
                running,
                generation: 1,
            });
            let error = backend
                .forward_read(tool_call("sources", &json!({})))
                .now_or_never()
                .ok_or("the folder refusal is ready before forwarding")?
                .expect_err("the missing folder is refused before using the upstream");
            named(&error);
            let upstream = backend.upstream.lock().await.connected.take();
            if let Some(upstream) = upstream {
                upstream.running.cancel().await?;
            }
            let source = SourceAddress::parse(&format!(
                "rift://source?namespace=local&project=web&worktree=.{}&path=lib.rs",
                if key == "web" { "" } else { "&profile=docs" },
            ))?;
            let error = proxy
                .source_backend(&source)
                .err()
                .ok_or("source folder refusal")?;
            assert!(error.message.contains("../web"), "{error}");
        }
        let mut own = tool_call("symbols", &json!({"context": "worktree=."}));
        proxy.call_route(&mut own, &no_meta).await?;
        std::fs::rename(&parked, &project)?;
        proxy.call_route(&mut call("symbols"), &no_meta).await?;
        let restored = project.canonicalize()?;
        assert_eq!(proxy.project_start("web")?.as_ref(), restored);
        let source = SourceAddress::parse("rift://source?namespace=local&project=web&path=lib.rs")?;
        assert!(std::ptr::eq(
            proxy.source_backend(&source)?,
            &raw const proxy.backends["web"]
        ));
        Ok(())
    }

    /// The rule for a registered project follows that project's own checkouts: with two, its
    /// live files and its `HEAD` need a worktree and its branch does not.
    #[tokio::test]
    async fn a_project_context_names_a_worktree_of_a_project_with_two() -> TestResult {
        let primary = tempfile::tempdir()?;
        let root = primary.path().canonicalize()?;
        let (_directory, sample, agent) = two_checkouts()?;
        let mut projects = rift_protocol::configuration::ProjectsConfiguration::default();
        projects.insert("sample".to_owned(), sample.to_string_lossy().into_owned());
        let registrations = super::projects::Registrations::accept(&root, &projects, &[], None)?;
        let proxy = RiftProxy::with_configuration(
            &root,
            test_identity(),
            OutputPolicy::All,
            &rift_protocol::configuration::ServerConfiguration::default(),
            registrations,
        );
        let no_meta = serde_json::Map::new();
        for (tool, arguments) in [
            ("symbols", json!({"context": "project=sample"})),
            (
                "symbols",
                json!({"context": "project=sample&revision=HEAD"}),
            ),
            ("change", json!({"from": "project=sample&revision=main"})),
        ] {
            let refusal = proxy
                .call_route(&mut tool_call(tool, &arguments), &no_meta)
                .await
                .err()
                .ok_or_else(|| format!("{tool} {arguments} names no worktree"))?;
            assert_eq!(
                refusal.slug().as_str(),
                "rift.server.context_required",
                "{tool} {arguments}"
            );
        }
        let branch = json!({"context": "project=sample&revision=main"});
        let route = proxy
            .call_route(&mut tool_call("symbols", &branch), &no_meta)
            .await?
            .ok_or("a branch of the project names a route")?;
        assert_eq!(route.route, super::WorktreeRoute::for_root(&sample)?);
        let compared = json!({
            "from": "project=sample&worktree=.",
            "to": "project=sample&worktree=agent-a",
        });
        let route = proxy
            .call_route(&mut tool_call("change", &compared), &no_meta)
            .await?
            .ok_or("live files of the project name a route")?;
        assert_eq!(route.route, super::WorktreeRoute::for_root(&agent)?);
        Ok(())
    }

    /// A registered project below the root of its repository is read from its own folder, in
    /// each checkout a context names.
    #[tokio::test]
    async fn a_project_inside_a_repository_routes_to_its_folder_in_each_checkout() -> TestResult {
        let primary = tempfile::tempdir()?;
        let root = primary.path().canonicalize()?;
        let (_directory, main, agent) = two_checkouts()?;
        let below = std::path::Path::new("packages").join("web");
        for checkout in [&main, &agent] {
            std::fs::create_dir_all(checkout.join(&below))?;
        }
        let mut projects = rift_protocol::configuration::ProjectsConfiguration::default();
        let registered = main.join(&below);
        projects.insert("web".to_owned(), registered.to_string_lossy().into_owned());
        let registrations = super::projects::Registrations::accept(&root, &projects, &[], None)?;
        let proxy = RiftProxy::with_configuration(
            &root,
            test_identity(),
            OutputPolicy::All,
            &rift_protocol::configuration::ServerConfiguration::default(),
            registrations,
        );
        let no_meta = serde_json::Map::new();
        for tool in ["edges", "flows", "search", "sources", "symbols"] {
            for (context, checkout) in [
                ("project=web&revision=main", &main),
                ("project=web&worktree=.", &main),
                ("project=web&worktree=.&staged=true", &main),
                ("project=web&worktree=agent-a", &agent),
            ] {
                let mut call = tool_call(tool, &json!({"context": context}));
                let route = proxy
                    .call_route(&mut call, &no_meta)
                    .await?
                    .ok_or("the context names a route")?;
                let folder = super::WorktreeRoute::for_root(&checkout.join(&below))?;
                assert_eq!(route.route, folder, "{tool} {context}");
            }
        }
        Ok(())
    }

    /// The proxy of the checkout `main`, which has the project `web` in `packages/web` and the
    /// profile `docs`, as `agent` has too, and registers `other`, another repository.
    fn proxy_of_several_projects(
        main: &std::path::Path,
        agent: &std::path::Path,
        other: &std::path::Path,
    ) -> TestResult<RiftProxy> {
        for checkout in [main, agent] {
            std::fs::create_dir_all(checkout.join("packages/web"))?;
            std::fs::create_dir(checkout.join("docs"))?;
            std::fs::write(
                checkout.join("rift.toml"),
                "[profiles.docs]\nroot = 'docs'\n",
            )?;
        }
        let mut projects = rift_protocol::configuration::ProjectsConfiguration::default();
        for (name, root) in [("web", &*main.join("packages/web")), ("other", other)] {
            projects.insert(name.to_owned(), root.to_string_lossy().into_owned());
        }
        let configuration = rift_server::load_configuration(main)?;
        let registrations = super::projects::Registrations::accept(main, &projects, &[], None)?
            .with_profiles(main, &configuration)?;
        Ok(RiftProxy::with_configuration(
            main,
            test_identity(),
            OutputPolicy::All,
            &rift_protocol::configuration::ServerConfiguration::default(),
            registrations,
        ))
    }

    /// Every project and profile of the repository a call reads is routed to its folder in
    /// the worktree the call names, and a project of another repository keeps its own. The
    /// scope `all` leaves out what that worktree does not have; a read of it is refused.
    #[tokio::test]
    async fn a_call_routes_every_project_of_its_repository() -> TestResult {
        let (_directory, main, agent) = two_checkouts()?;
        let (_other_directory, other, _other_agent) = two_checkouts()?;
        let web = std::path::Path::new("packages").join("web");
        let proxy = proxy_of_several_projects(&main, &agent, &other)?;
        let no_meta = serde_json::Map::new();
        let all: rift_protocol::read::SearchParams =
            serde_json::from_value(json!({"query": "beacon", "scope": "all"}))?;
        let profile = super::identity::profile_key("docs");
        let read = async |context: &str| {
            let mut call = tool_call("search", &json!({"context": context}));
            let route = proxy
                .call_route(&mut call, &no_meta)
                .await?
                .ok_or("the context names a route")?;
            let roots = super::CALL_ROUTE
                .scope(route, async {
                    proxy.candidate_backends(&all).map(|backends| {
                        backends
                            .into_iter()
                            .map(|(name, backend)| (name.to_owned(), backend.call_root()))
                            .collect::<std::collections::BTreeMap<_, _>>()
                    })
                })
                .await?;
            Ok::<_, Box<dyn std::error::Error>>(roots)
        };
        for (context, checkout) in [
            ("worktree=.", &main),
            ("worktree=agent-a", &agent),
            ("worktree=agent-a&profile=docs", &agent),
            ("project=web&worktree=agent-a", &agent),
        ] {
            let expected = [
                ("local".to_owned(), checkout.clone()),
                ("other".to_owned(), other.clone()),
                ("web".to_owned(), checkout.join(&web)),
                (profile.clone(), checkout.join("docs")),
            ]
            .map(|(name, root)| (name, Some(Arc::<std::path::Path>::from(root))));
            let expected = std::collections::BTreeMap::from(expected);
            assert_eq!(read(context).await?, expected, "{context}");
        }

        let served = rift_protocol::identity::SymbolNamespace::Local;
        let address = async |context: &str, selectors: &str| {
            let mut call = tool_call("sources", &json!({"context": context}));
            let route = proxy
                .call_route(&mut call, &no_meta)
                .await?
                .ok_or("the context names a route")?;
            let address = rift_protocol::identity::SourceAddress::parse(&format!(
                "rift://source?namespace=local&{selectors}&path=lib.rs"
            ))?;
            let selected = super::CALL_ROUTE
                .scope(route, async {
                    proxy
                        .candidate_backend(&call, &served, Some(&address))
                        .map(|_| ())
                })
                .await;
            Ok::<_, Box<dyn std::error::Error>>(selected.err().map(|error| error.slug()))
        };
        let elsewhere = Some(errors::server::context_address_worktree::SLUG);
        for (context, selectors, refusal) in [
            ("worktree=agent-a", "project=web&worktree=agent-a", None),
            ("worktree=agent-a", "project=web&worktree=.", elsewhere),
            ("worktree=agent-a", "project=other&worktree=.", None),
            (
                "worktree=agent-a",
                "project=other&worktree=agent-a",
                elsewhere,
            ),
            ("revision=main", "project=web&worktree=agent-a", None),
        ] {
            let answered = address(context, selectors).await?;
            assert_eq!(answered, refusal, "{context} {selectors}");
        }

        std::fs::remove_dir(agent.join(&web))?;
        let left = read("worktree=agent-a").await?;
        assert!(!left.contains_key("web"), "{left:?}");
        assert_eq!(left.len(), 3, "{left:?}");
        let commit = read("worktree=agent-a&revision=main").await?;
        assert_eq!(
            commit["web"].as_deref(),
            Some(main.join(&web).as_path()),
            "a commit is read from the registered folder"
        );
        assert_eq!(commit["local"].as_deref(), Some(agent.as_path()));
        assert_eq!(
            address("worktree=agent-a", "project=web").await?,
            Some(errors::server::context_project_folder_missing::SLUG)
        );
        Ok(())
    }

    /// A context that names a registered project resolves its worktree and profile in that
    /// project's repository and routes the backend of that project or profile; a project no
    /// registration names is refused with one row per registered project.
    #[tokio::test]
    async fn a_project_context_routes_the_backend_of_the_project_it_names() -> TestResult {
        use super::{CALL_ROUTE, CallToolRequest, ClientRequest, WorktreeRoute};
        use rmcp::model::GetExtensions as _;

        let primary = tempfile::tempdir()?;
        let root = primary.path().canonicalize()?;
        let registered = tempfile::tempdir()?;
        let sample = registered.path().canonicalize()?;
        rift_history::fixture::init(&sample);
        std::fs::create_dir_all(sample.join("docs"))?;
        std::fs::write(sample.join("docs/lib.rs"), "pub fn amber() {}\n")?;
        std::fs::write(sample.join("rift.toml"), "[profiles.docs]\nroot = 'docs'\n")?;
        rift_history::fixture::commit_all(&sample, "add docs");
        let mut configuration = rift_protocol::configuration::WorkspaceConfiguration::default();
        configuration
            .projects
            .insert("sample".to_owned(), sample.to_string_lossy().into_owned());
        let registrations =
            super::projects::Registrations::accept(&root, &configuration.projects, &[], None)?
                .with_profiles(&root, &configuration)?;
        let proxy = RiftProxy::with_configuration(
            &root,
            test_identity(),
            OutputPolicy::All,
            &rift_protocol::configuration::ServerConfiguration::default(),
            registrations,
        );
        let call = |context: &str| {
            CallToolRequestParams::new("symbols").with_arguments(
                json!({"symbol": "rift://symbol/rust/app#load", "context": context})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let no_meta = serde_json::Map::new();
        let forwarded = || {
            ClientRequest::CallToolRequest(CallToolRequest::new(CallToolRequestParams::new(
                "symbols",
            )))
        };

        for (context, backend, folder) in [
            ("project=sample", "sample", sample.clone()),
            (
                "project=sample&profile=docs",
                "sample:docs",
                sample.join("docs"),
            ),
        ] {
            let route = proxy
                .call_route(&mut call(context), &no_meta)
                .await?
                .ok_or("a context string names a route")?;
            assert_eq!(route.route, WorktreeRoute::for_root(&folder)?, "{context}");
            let backend = proxy.backends.get(backend).ok_or("a registered backend")?;
            let routed = CALL_ROUTE
                .scope(route.clone(), async { backend.routed(forwarded()) })
                .await?;
            assert_eq!(
                routed.extensions().get::<WorktreeRoute>(),
                Some(&WorktreeRoute::for_root(&folder)?),
                "{context}"
            );
            let primary = CALL_ROUTE
                .scope(route, async { proxy.routed(forwarded()) })
                .await?;
            assert_eq!(
                primary.extensions().get::<WorktreeRoute>(),
                None,
                "{context}"
            );
        }

        let unknown = proxy
            .call_route(&mut call("project=other&profile=docs"), &no_meta)
            .await
            .err()
            .ok_or("an unknown project is refused")?;
        assert_eq!(
            unknown.slug().as_str(),
            "rift.server.context_project_unknown"
        );
        assert_eq!(
            unknown.message(),
            format!(
                "There is no project other registered in rift.toml. Registered projects are:\n\ncontext: project=sample  | {}",
                rift_history::fixture::printed_folder(&sample)
            )
        );
        let profile = proxy
            .call_route(&mut call("project=sample&profile=web"), &no_meta)
            .await
            .err()
            .ok_or("an unknown profile of a registered project is refused")?;
        assert_eq!(
            profile.slug().as_str(),
            "rift.server.context_profile_unknown"
        );

        Ok(())
    }

    /// A call forwarded to the backend of a registered project carries its context without
    /// the project, which that backend serves as its own files; another context is unchanged.
    #[test]
    fn a_forwarded_context_leaves_out_the_project_its_backend_serves() {
        let forwarded_context = |context: &str| {
            let call = CallToolRequestParams::new("symbols").with_arguments(
                json!({"symbol": "rift://symbol/rust/app#load", "context": context})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            super::without_context_project(call)
                .arguments
                .and_then(|arguments| arguments.get("context").cloned())
        };
        assert_eq!(
            forwarded_context("project=sample&profile=docs&revision=main"),
            Some(json!("worktree=.&revision=main&profile=docs"))
        );
        assert_eq!(
            forwarded_context("profile=docs"),
            Some(json!("profile=docs"))
        );
    }

    /// The backend of a registered project or profile answers under its own context; the
    /// proxy names the project and the profile in the context the answer prints, and never
    /// names the served project.
    #[test]
    fn an_answer_names_the_project_and_the_profile_its_backend_read() -> TestResult {
        let answered = |backend: &str| -> TestResult<String> {
            let mut context = Some(serde_json::from_value(json!({
                "value": "worktree=agent-a",
                "worktree": "/work/example-project/.claude/worktrees/agent-a",
            }))?);
            super::candidates::restore_owner(&mut context, backend);
            Ok(context.ok_or("the answer keeps its context")?.to_string())
        };
        assert_eq!(answered("sample")?, "worktree=agent-a&project=sample");
        assert_eq!(
            answered("sample:docs")?,
            "worktree=agent-a&project=sample&profile=docs"
        );
        assert_eq!(answered(":docs")?, "worktree=agent-a&profile=docs");
        assert_eq!(answered("local")?, "worktree=agent-a");
        let replayed = rift_protocol::context::ReadContext::parse(&format!(
            "context: {}",
            answered("sample:docs")?
        ))?;
        assert_eq!(
            super::identity::backend_key(&super::candidates::candidate_route(Some(&replayed))?),
            Some("sample:docs".to_owned())
        );
        Ok(())
    }

    /// Over the wire, a call without context in a repository with two checkouts completes as
    /// a tool result with `isError` whose text names each worktree with its absolute folder.
    #[tokio::test]
    async fn a_call_without_context_completes_as_a_tool_error_over_the_wire() -> TestResult {
        use rmcp::ServiceExt as _;

        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
        let linked_parent = tempfile::tempdir()?;
        let agent = linked_parent.path().join("agent-a");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/toml-errors",
                agent.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        let agent = agent.canonicalize()?;
        let proxy = RiftProxy::new(&main, test_identity(), OutputPolicy::default());
        let (proxy_half, client_half) = tokio::io::duplex(64 * 1024);
        let connection = tokio::spawn(serve_connection(proxy, proxy_half));
        let client = Box::pin(().serve(client_half)).await?;

        let result = client
            .call_tool(
                CallToolRequestParams::new("symbols").with_arguments(
                    json!({"symbol": "rift://symbol/rust/app#load"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                ),
            )
            .await?;
        assert_eq!(result.is_error, Some(true));
        let text = result
            .content
            .iter()
            .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
            .collect::<String>();
        let main_folder = rift_history::fixture::printed_folder(&main);
        let agent_folder = rift_history::fixture::printed_folder(&agent);
        let width = main_folder.len().max(agent_folder.len());
        assert_eq!(
            text,
            format!(
                "error - invalid request\n\
                 context is required: this repository has several worktrees. Pass the context \
                 of the worktree whose folder holds your working directory:\n\n\
                 context: worktree=.        | {main_folder:<width$}  | main\n\
                 context: worktree=agent-a  | {agent_folder:<width$}  | feat/toml-errors\n"
            )
        );
        client.cancel().await?;
        connection.abort();
        Ok(())
    }

    /// A connection keeps a bounded number of `subscriptions/listen` streams: one more ends
    /// with an error, and streams the client leaves make room.
    #[tokio::test]
    async fn a_connection_keeps_a_bounded_number_of_listen_streams() -> TestResult {
        use crate::checkout_watch::LISTEN_STREAMS_MAX;
        use rmcp::ClientServiceExt as _;

        let directory = tempfile::tempdir()?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        let (proxy_half, client_half) = tokio::io::duplex(64 * 1024);
        let connection = tokio::spawn(serve_connection(proxy, proxy_half));
        let client = Box::pin(().serve_with_lifecycle(
            client_half,
            rmcp::ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        ))
        .await?;
        let tools = rmcp::model::SubscriptionFilter::builder()
            .tools_list_changed()
            .build();
        let mut streams = Vec::with_capacity(LISTEN_STREAMS_MAX + 1);
        for _ in 0..=LISTEN_STREAMS_MAX {
            streams.push(client.peer().listen(tools.clone()).await?);
        }
        let ends = streams.iter_mut().map(|stream| Box::pin(stream.next()));
        let (ended, _, open) = tokio::time::timeout(
            Duration::from_secs(10),
            futures_util::future::select_all(ends),
        )
        .await?;
        assert!(
            matches!(&ended, Err(ServiceError::McpError(error))
                if error.message.contains(&LISTEN_STREAMS_MAX.to_string())),
            "{ended:?}"
        );
        assert_eq!(open.len(), LISTEN_STREAMS_MAX);
        drop(open);
        drop(streams);

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let mut stream = client.peer().listen(tools.clone()).await?;
                let wait = Duration::from_millis(200);
                if tokio::time::timeout(wait, stream.next()).await.is_err() {
                    return Ok::<_, ServiceError>(());
                }
            }
        })
        .await??;
        client.cancel().await?;
        connection.abort();
        Ok(())
    }

    #[test]
    fn forwarding_uses_the_tool_time_read_at_startup() -> TestResult {
        let directory = tempfile::tempdir()?;
        let file = directory.path().join("rift.toml");
        std::fs::write(
            &file,
            "[server.timeouts]\nindex='2s'\nsymbols='230ms'\nsearch='3s'\n",
        )?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::All);
        std::fs::write(file, "[server.timeouts]\nindex='9s'\n")?;
        for (name, millis) in [
            ("symbols", 12_230),
            ("search_candidates", 15_000),
            ("search_retrieval", 15_000),
            ("edges", 22_000),
        ] {
            let request = super::ClientRequest::CallToolRequest(super::CallToolRequest::new(
                CallToolRequestParams::new(name),
            ));
            assert_eq!(
                proxy.request_budget(&request),
                Duration::from_millis(millis),
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn registered_worktree_and_profiles_use_the_main_server_time() -> TestResult {
        let main = tempfile::tempdir()?;
        rift_history::fixture::init(main.path());
        let file = main.path().join("rift.toml");
        std::fs::write(&file, "[server.timeouts]\nindex='2s'\nsearch='30s'\n")?;
        rift_history::fixture::commit_all(main.path(), "set timeouts");
        let primary = tempfile::tempdir()?;
        let linked = primary.path().join("agent-a");
        rift_history::fixture::git(
            main.path(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().ok_or("temporary path")?,
                "HEAD",
            ],
        );
        std::fs::create_dir(linked.join("docs"))?;
        std::fs::write(
            linked.join("rift.toml"),
            "[server.timeouts]\nindex='1s'\nsearch='1s'\n[profiles.docs]\nroot='docs'\n",
        )?;
        std::fs::write(
            primary.path().join("rift.toml"),
            "[projects]\nsample='agent-a'\n",
        )?;
        let configuration = rift_server::load_configuration(primary.path())?;
        let registrations = super::projects::Registrations::accept(
            primary.path(),
            &configuration.projects,
            &[],
            None,
        )?
        .with_profiles(primary.path(), &configuration)?;
        std::fs::write(file, "[server.timeouts]\nsearch='3s'\n")?;
        for key in ["sample", "sample:docs"] {
            let server = registrations
                .server(key)
                .ok_or("registered project or profile")?;
            assert_eq!(
                super::forward_budget(server, "search"),
                Duration::from_secs(42)
            );
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn linked_projects_and_their_profiles_keep_their_own_search_time() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let project = root.join("sample");
        std::fs::create_dir_all(project.join("docs"))?;
        std::fs::write(
            root.join("rift.toml"),
            "[server.timeouts]\nindex='1s'\nsearch='1s'\n[projects]\nsample='sample'\n",
        )?;
        let file = project.join("rift.toml");
        std::fs::write(
            &file,
            "[server.timeouts]\nindex='4s'\nsearch='5s'\n[profiles.docs]\nroot='docs'\n",
        )?;
        let configuration = rift_server::load_configuration(root)?;
        let registrations =
            super::projects::Registrations::accept(root, &configuration.projects, &[], None)?
                .with_profiles(root, &configuration)?;
        let proxy = RiftProxy::with_configuration(
            root,
            test_identity(),
            OutputPolicy::All,
            &configuration.server,
            registrations,
        );
        std::fs::write(file, "[server.timeouts]\nsearch='7s'\n")?;
        let request = super::ClientRequest::CallToolRequest(super::CallToolRequest::new(
            CallToolRequestParams::new("search"),
        ));
        assert_eq!(proxy.request_budget(&request), Duration::from_secs(12));
        for key in ["sample", "sample:docs"] {
            let backend = proxy
                .backends
                .get(key)
                .ok_or("registered project or profile")?;
            assert_eq!(backend.request_budget(&request), Duration::from_secs(19));
        }

        // Even when the primary would have stopped waiting, the linked producer can answer.
        let backend = proxy.backends.get("sample").ok_or("linked project")?;
        let (running, _silent) = direct_upstream();
        {
            let mut slot = backend.upstream.lock().await;
            slot.connected = Some(Upstream {
                running,
                generation: 0,
            });
            slot.generation_next = 1;
        }
        let query = selected_pattern("beacon", "local@sample")?;
        let started = tokio::time::Instant::now();
        let response = proxy.query_forward(&query).await;
        assert!(response.is_err() || response.is_ok_and(|answer| answer.is_err()));
        assert_eq!(started.elapsed(), Duration::from_secs(19));
        Ok(())
    }

    /// A proxy that never reached its server advertises the instructions it built from its
    /// own root, so a client that reads them once gets the full text.
    #[test]
    fn initial_info_carries_the_instructions_before_any_upstream_connect() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        assert!(proxy.lock_advertised().is_none(), "no upstream connected");
        let root = directory.path().canonicalize().expect("canonical root");
        assert_eq!(
            proxy.advertised_info().instructions,
            Some(crate::server::instructions(&root))
        );
    }

    #[test]
    fn mirrored_advertisement_carries_the_upstream_facts() {
        let peer_info = ServerPeerInfo::new(
            ProtocolVersion::default(),
            ServerCapabilities::builder().enable_tools().build(),
        )
        .with_instructions("upstream instructions");
        let info = mirrored_info(&peer_info, "local instructions");
        assert_eq!(
            info.instructions.as_deref(),
            Some("local instructions"),
            "the proxy keeps the instructions it built"
        );
        assert!(info.capabilities.tools.is_some());
        assert_eq!(
            serde_json::to_value(&info.capabilities).unwrap_or_default()["experimental"],
            json!({"codex/sandbox-state-meta": {}}),
            "the proxy declares the sandbox state it reads"
        );
        assert_eq!(
            info.server_info.name, "rift",
            "an upstream without an identity falls back to this binary's own"
        );
    }

    #[test]
    fn advertised_info_serves_the_initial_info_then_the_recorded_mirror() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        assert_eq!(proxy.advertised_info().server_info.name, "rift");
        let mirrored = initial_info(&test_identity(), "").with_instructions("recorded");
        *proxy.lock_advertised() = Some(mirrored);
        assert_eq!(
            proxy.advertised_info().instructions.as_deref(),
            Some("recorded")
        );
    }

    #[test]
    fn proxy_errors_carry_registered_slugs_and_sources() {
        let quit = errors::mcp::proxy_unexpected_quit().error();
        assert_eq!(quit.slug(), errors::mcp::proxy_unexpected_quit::SLUG);
        let rendered = quit.to_string();
        assert_eq!(
            rendered,
            "MCP service ended unexpectedly; report this internal failure with its full context"
        );
        assert!(std::error::Error::source(&quit).is_none());

        let initialize = errors::mcp::proxy_initialization_failed()
            .source(rmcp::service::ServerInitializeError::Cancelled)
            .error();
        assert_eq!(
            initialize.slug(),
            errors::mcp::proxy_initialization_failed::SLUG
        );
        let rendered_initialize = initialize.to_string();
        assert!(
            rendered_initialize.contains("MCP proxy initialization failed"),
            "{rendered_initialize}"
        );
        assert!(std::error::Error::source(&initialize).is_some());
    }

    #[test]
    fn an_answer_of_another_kind_refuses_as_unexpected() {
        let refusal = super::answered_as(ServerResult::empty(()), |result| match result {
            ServerResult::ListToolsResult(result) => Some(result),
            _ => None,
        })
        .expect_err("an answer of another kind must refuse")
        .mcp()
        .tool_error(wire::ErrorPhase::Read);
        assert!(
            refusal.message.contains("forwarded request"),
            "{}",
            refusal.message
        );
    }

    /// Bound on a stalled forward in the unanswered-server case, far past the budget the
    /// workspace below gives it: a forward still waiting here has no bound of its own.
    const STALLED_FORWARD_MAX: Duration = Duration::from_secs(600);

    /// A server that accepted the connection and then stopped answering: the forward
    /// refuses once the budget the workspace's `[server]` table sets passes, and the
    /// refusal is one the caller can retry.
    #[tokio::test(start_paused = true)]
    async fn a_forward_the_server_never_answers_refuses_at_its_budget() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("rift.toml"),
            "[server]\ntimeouts.index = \"1s\"\ntimeouts.search = \"1s\"\n",
        )?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        let (running, upstream_silent) = direct_upstream();
        {
            let mut slot = proxy.upstream.lock().await;
            slot.connected = Some(Upstream {
                running,
                generation: 0,
            });
            slot.generation_next = 1;
        }

        let started = tokio::time::Instant::now();
        // A silent server answers nothing, so the forward's `answer` never runs.
        let forward = rift_tracing::traced!(component = "mcp", operation = "tools/call", async {
            let request = super::list_tools_request(None);
            proxy
                .forward(request, |_answer| None::<ListToolsResult>)
                .await
        });
        let answered = tokio::time::timeout(STALLED_FORWARD_MAX, forward)
            .await
            .map_err(|_elapsed| "the forward kept waiting for a silent server past its budget")?;
        let waited = started.elapsed();
        let refusal = answered.expect_err("a silent server must refuse the forward");

        assert_eq!(
            waited,
            Duration::from_secs(1) + super::FORWARD_ANSWER_GRACE,
            "the forward waits out the index wait and the grace, then refuses"
        );
        let data = refusal
            .data
            .ok_or("the refusal carries its classification")?;
        assert_eq!(data["code"], json!("temporarily_unavailable"), "{data}");
        assert!(
            refusal.message.contains("did not answer"),
            "{}",
            refusal.message
        );
        drop(recorder);
        let records = drain.queued_records();
        let table = records
            .iter()
            .find(|record| record.message() == "operations in flight")
            .ok_or("the budget's end published the operations in flight")?;
        let table: serde_json::Value = serde_json::from_str(table.fields())?;
        assert_eq!(table["reason"], "forward budget", "{table}");
        let listed: serde_json::Value =
            serde_json::from_str(table["operations"].as_str().ok_or("operations")?)?;
        assert!(
            listed
                .as_array()
                .into_iter()
                .flatten()
                .any(|entry| entry["operation"] == "tools/call"),
            "{table}"
        );

        // The silent server received the request, then its cancellation, both naming
        // one request id: the budget's end cancels the work instead of abandoning it.
        let mut received = tokio::io::BufReader::new(upstream_silent).lines();
        let request: serde_json::Value = serde_json::from_str(
            &received
                .next_line()
                .await?
                .ok_or("the request reached the server")?,
        )?;
        let cancellation: serde_json::Value = serde_json::from_str(
            &received
                .next_line()
                .await?
                .ok_or("the cancellation reached the server")?,
        )?;
        assert_eq!(request["method"], json!("tools/list"), "{request}");
        assert_eq!(
            cancellation["method"],
            json!("notifications/cancelled"),
            "{cancellation}"
        );
        assert_eq!(
            cancellation["params"]["requestId"], request["id"],
            "{cancellation}"
        );
        Ok(())
    }

    /// The servers of one workspace that follow each other on one port, each with a token of
    /// its own. The recorded server is the one of now; it refuses the token of any other.
    #[derive(Clone)]
    struct Successors {
        election: Arc<crate::election::ElectionGuard>,
        port: u16,
        now: Arc<AtomicUsize>,
        /// How many of them, from the first, are replaced while they answer `tools/list`.
        ending: usize,
        /// Fires when the second server is asked for anything, before it answers.
        second_asked: tokio_util::sync::CancellationToken,
        /// The status each `tools/list` ended with, in the order they arrived.
        listed: Arc<std::sync::Mutex<Vec<u16>>>,
    }

    impl Successors {
        fn token(server: usize) -> String {
            let letter = ["a", "b", "c", "d"][server];
            letter.repeat(SERVER_TOKEN_LENGTH)
        }

        /// Records the next server in place of the one of now.
        fn replace(&self) {
            let next = self.now.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            self.record(next);
        }

        fn record(&self, server: usize) {
            let lock = ServerLock {
                token: Self::token(server),
                ..recorded_lock(self.port)
            };
            self.election
                .publish(&lock)
                .expect("the next server is recorded");
        }

        fn listed(&self) -> Vec<u16> {
            self.listed.lock().expect("no test panics here").clone()
        }
    }

    /// Answers `request` as the server of now does.
    async fn answered_by_successor(
        axum::extract::State(servers): axum::extract::State<Successors>,
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        use axum::http::{StatusCode, header};
        use axum::response::IntoResponse as _;
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX)
            .await
            .expect("the request body is read");
        let lists = body
            .windows(b"tools/list".len())
            .any(|window| window == b"tools/list");
        let now = servers.now.load(AtomicOrdering::SeqCst);
        if now == 1 {
            servers.second_asked.cancel();
        }
        let presented = parts.headers.get(header::AUTHORIZATION);
        let expected = format!("Bearer {}", Successors::token(now));
        let response = if presented.is_none_or(|token| token.as_bytes() != expected.as_bytes()) {
            let scheme = [(header::WWW_AUTHENTICATE, "Bearer")];
            (StatusCode::UNAUTHORIZED, scheme).into_response()
        } else if lists && now < servers.ending {
            servers.replace();
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        } else {
            let request = axum::extract::Request::from_parts(parts, axum::body::Body::from(body));
            next.run(request).await
        };
        if lists {
            let mut listed = servers.listed.lock().expect("no test panics here");
            listed.push(response.status().as_u16());
        }
        response
    }

    /// The servers of the workspace at `root`, the first `ending` of them replaced while they
    /// answer `tools/list`. The task serves them until it is aborted.
    async fn successors(
        root: &std::path::Path,
        ending: usize,
    ) -> TestResult<(Successors, tokio::task::JoinHandle<()>)> {
        let upstream = StructuredUpstream {
            root: root.to_string_lossy().into_owned(),
        };
        serve_upstream(root, ending, upstream).await
    }

    async fn serve_upstream(
        root: &std::path::Path,
        ending: usize,
        upstream: impl rmcp::ServerHandler + Clone + 'static,
    ) -> TestResult<(Successors, tokio::task::JoinHandle<()>)> {
        use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let servers = Successors {
            election: Arc::new(claim(root)?),
            port: listener.local_addr()?.port(),
            now: Arc::default(),
            ending,
            second_asked: tokio_util::sync::CancellationToken::new(),
            listed: Arc::default(),
        };
        servers.record(0);
        let service = rmcp::transport::StreamableHttpService::new(
            move || Ok(upstream.clone()),
            Arc::new(NeverSessionManager::default()),
            rmcp::transport::StreamableHttpServerConfig::default()
                .with_legacy_session_mode(false)
                .with_json_response(true),
        );
        let router = axum::Router::new()
            .nest_service(crate::http::MCP_PATH, service)
            .layer(axum::middleware::map_response(
                crate::http::server_result_metadata,
            ))
            .layer(axum::middleware::from_fn_with_state(
                servers.clone(),
                answered_by_successor,
            ));
        let served = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok((servers, served))
    }

    #[tokio::test]
    async fn proxy_reads_every_ranked_symbol_of_a_map_larger_than_one_frame() -> TestResult {
        use rift_protocol::map::MapHub;
        use rift_protocol::read::{ExactKind, SymbolAddress};

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        crate::server::hermetic_workspace(root, "")?;
        std::fs::write(root.join("guide.md"), "# Guide\n")?;
        let server = crate::server::RiftMcp::build_settled_unwatched(
            root,
            rift_index::WorkspaceIndexLimits::default(),
        )
        .await?;
        let published = server.known_dependency_context().await;
        let mut map = published.workspace_map().clone();
        let prefix = "a".repeat(840);
        map.hubs = (0..20_001)
            .map(|index| MapHub {
                symbol: SymbolAddress::parse(&format!("rift://symbol/rust/app#{prefix}{index}"))
                    .expect("valid symbol"),
                kind: ExactKind("function".to_owned()),
                references: 20_001 - index,
            })
            .collect();
        map.referenced_symbols = map.hubs.len();
        assert!(serde_json::to_vec(&map)?.len() > crate::transport::INBOUND_FRAME_BYTES_MAX);
        let expected = map.hubs.clone();
        server.install_test_map(map.into()).await;
        let (_servers, listener) = serve_upstream(root, 0, server).await?;
        let proxy = RiftProxy::new(root, test_identity(), OutputPolicy::All);
        let mut uri = crate::resource::MAP_URI.to_owned();
        let mut seen = 0;
        for page in 1..=expected.len() {
            let response = proxy
                .forward_resource(ReadResourceRequestParams::new(uri.clone()))
                .await?;
            let ReadResourceResponse::Complete(answer) = response else {
                return Err("map must be complete".into());
            };
            let ResourceContents::TextResourceContents {
                text,
                uri: returned,
                ..
            } = &answer.contents[1]
            else {
                return Err("expected map JSON".into());
            };
            assert_eq!(returned, &uri);
            let value: serde_json::Value = serde_json::from_str(text)?;
            let info = &value["pagination"];
            assert_eq!(info["page"], page);
            assert_eq!(info["total"], expected.len());
            assert_eq!(value.get("docs").is_some(), page == 1);
            let hubs: Vec<MapHub> = serde_json::from_value(value["hubs"].clone())?;
            assert!(!hubs.is_empty());
            for hub in hubs {
                assert_eq!(hub, expected[seen]);
                seen += 1;
            }
            if seen == expected.len() {
                assert_eq!(info["pages"], page);
                assert!(info.get("next").is_none());
                break;
            }
            uri = info["next"].as_str().ok_or("missing next page")?.to_owned();
            assert_eq!(uri, format!("rift://map?page={}", page + 1));
        }
        assert_eq!(seen, expected.len());
        listener.abort();
        Ok(())
    }

    /// Forwards one `tools/list` through `proxy`, as a client's request does.
    async fn list_forwarded(proxy: &RiftProxy) -> Result<ListToolsResult, ErrorData> {
        Box::pin(
            proxy.forward(super::list_tools_request(None), |answer| match answer {
                ServerResult::ListToolsResult(tools) => Some(tools),
                _ => None,
            }),
        )
        .await
    }

    /// The server is replaced while the proxy sends nothing, and the one after it is replaced
    /// while it answers: the held connection is refused, the second server ends the request,
    /// and the third one answers it.
    #[tokio::test]
    async fn a_request_is_answered_past_two_replaced_servers() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (servers, served) = successors(directory.path(), 2).await?;
        // The first server answers nothing but the proxy's connect.
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        proxy.leased_peer(None).await?;
        servers.replace();

        let tools = list_forwarded(&proxy)
            .await
            .map_err(|refusal| format!("{:?}: {refusal:?}", servers.listed()))?;

        assert_eq!(tools.tools[0].name, "search");
        assert_eq!(servers.listed(), [401, 500, 200]);
        served.abort();
        Ok(())
    }

    /// A request that two servers took and ended on is refused, not sent to a third.
    #[tokio::test]
    async fn a_request_two_servers_ended_on_is_refused() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (servers, served) = successors(directory.path(), 3).await?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());

        let refusal = list_forwarded(&proxy)
            .await
            .expect_err("a server that always fails is reported");

        assert_operator_refusal(&refusal);
        assert!(
            refusal.message.contains("failed the forwarded request"),
            "{}",
            refusal.message
        );
        assert_eq!(servers.listed(), [500, 500]);
        served.abort();
        Ok(())
    }

    /// A client that stops waiting while the proxy connects to the next server ends the
    /// request there: that server is never sent it.
    #[tokio::test]
    async fn a_request_its_client_ended_is_not_sent_again() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (servers, served) = successors(directory.path(), 1).await?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());

        let ended = servers.second_asked.clone();
        let answered = Box::pin(crate::blocking::answering(ended, list_forwarded(&proxy))).await;

        assert!(answered.is_err(), "an ended request answers nothing");
        // The connect the request had started ends too, and sends nothing more.
        proxy.leased_peer(None).await?;
        assert_eq!(servers.listed(), [500]);
        served.abort();
        Ok(())
    }

    /// A refused connection reaches no server; an answer that is no MCP message came from one.
    #[tokio::test]
    async fn a_refused_connection_was_never_taken() -> TestResult {
        let port = {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            listener.local_addr()?.port()
        };
        let refused = reqwest::Client::builder()
            .no_proxy()
            .build()?
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .expect_err("nothing listens on the port");
        let failed = |error: StreamableHttpError<reqwest::Error>| {
            ServiceError::TransportSend(DynamicTransportError::from_parts(
                "probe",
                TypeId::of::<()>(),
                Box::new(error),
            ))
        };
        let refused = failed(StreamableHttpError::Client(refused));
        let ended = failed(StreamableHttpError::UnexpectedServerResponse(
            "HTTP 500".into(),
        ));

        assert!(never_taken(&refused));
        assert!(!never_taken(&ended));
        assert!(!never_taken(&ServiceError::TransportClosed));

        let mut resends = Resends::default();
        let sent = [&refused, &ended, &refused].map(|failure| resends.follow(failure, false));
        assert_eq!(sent, [true, true, false], "three sends at most");
        Ok(())
    }

    /// A sibling's retirement of a shared connection does not spend the one resend of a
    /// request that may already have reached a server.
    #[test]
    fn a_retired_connection_close_keeps_the_resend_for_the_next_server() {
        let closed = ServiceError::TransportClosed;
        let mut resends = Resends::default();
        assert!(resends.follow(&closed, false));
        assert!(resends.follow(&closed, true));
        assert!(!resends.follow(&closed, false));
        let mut resends = Resends::default();
        for _send in 1..super::FORWARD_SENDS_MAX {
            assert!(resends.follow(&closed, true));
        }
        assert!(!resends.follow(&closed, true));
    }

    /// The resend decision reads retirement from the shared slot, both while the sibling
    /// reconnects and after its successor is installed.
    #[tokio::test]
    async fn a_siblings_connection_change_is_found_in_the_shared_slot() {
        let mut slot = super::UpstreamSlot::empty();
        let (running, _first) = direct_upstream();
        slot.connected = Some(Upstream {
            running,
            generation: 0,
        });
        assert!(!slot.retired(0));
        let mut resends = Resends::default();
        assert!(resends.follow(&ServiceError::TransportClosed, slot.retired(0)));
        drop(slot.connected.take());
        assert!(slot.retired(0));
        let (running, _second) = direct_upstream();
        slot.connected = Some(Upstream {
            running,
            generation: 1,
        });
        assert!(slot.retired(0));
        assert!(!slot.retired(1));
        assert!(resends.follow(&ServiceError::TransportClosed, slot.retired(0)));
        assert!(!resends.follow(&ServiceError::TransportClosed, slot.retired(1)));
    }

    /// Siblings replace two connections while the same forwarded call is waiting on them.
    /// The call itself finds those generations retired and reaches the installed successor.
    #[tokio::test]
    async fn a_forward_finds_both_connections_retired_by_its_siblings() -> TestResult {
        use tokio::io::AsyncWriteExt as _;
        let directory = tempfile::tempdir()?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        let (first, mut first_half) = direct_upstream();
        let (second, mut second_half) = direct_upstream();
        let (third, mut third_half) = direct_upstream();
        {
            let mut slot = proxy.upstream.lock().await;
            slot.connected = Some(Upstream {
                running: first,
                generation: 0,
            });
            slot.generation_next = 3;
        }
        let forwarded = async {
            list_forwarded(&proxy)
                .await
                .map_err(|error| -> Box<dyn std::error::Error> { error.to_string().into() })
        };
        let replaced = async {
            for (half, running, generation) in
                [(&mut first_half, second, 1), (&mut second_half, third, 2)]
            {
                let mut line = String::new();
                tokio::io::BufReader::new(&mut *half)
                    .read_line(&mut line)
                    .await?;
                let request: serde_json::Value = serde_json::from_str(&line)?;
                assert_eq!(request["method"], "tools/list");
                let old = proxy.upstream.lock().await.connected.replace(Upstream {
                    running,
                    generation,
                });
                drop(old);
                half.shutdown().await?;
            }
            let mut line = String::new();
            tokio::io::BufReader::new(&mut third_half)
                .read_line(&mut line)
                .await?;
            let request: serde_json::Value = serde_json::from_str(&line)?;
            assert_eq!(request["method"], "tools/list");
            let response = json!({
                "jsonrpc": "2.0", "id": request["id"], "result": {"tools": []}
            });
            third_half
                .write_all(response.to_string().as_bytes())
                .await?;
            third_half.write_all(b"\n").await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        // If a retired close spends the resend, try_join returns that refusal immediately
        // while the third transport is still waiting for its request.
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(forwarded, replaced)
        })
        .await??;
        Ok(())
    }

    /// The sends of one request share its budget: a server that ends five seconds into the
    /// answer leaves the next one what remains.
    #[tokio::test(start_paused = true)]
    async fn the_sends_of_a_request_share_its_budget() -> TestResult {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("rift.toml"),
            "[server]\ntimeouts.index = \"1s\"\ntimeouts.search = \"1s\"\n",
        )?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        let (running, mut first_half) = direct_upstream();
        {
            let mut slot = proxy.upstream.lock().await;
            slot.connected = Some(Upstream {
                running,
                generation: 0,
            });
            slot.generation_next = 2;
        }
        let (running, _second_silent) = direct_upstream();
        let second = Upstream {
            running,
            generation: 1,
        };
        let started = tokio::time::Instant::now();
        let replaced = async {
            let mut line = String::new();
            tokio::io::BufReader::new(&mut first_half)
                .read_line(&mut line)
                .await?;
            tokio::time::advance(Duration::from_secs(5)).await;
            let _first = proxy.upstream.lock().await.connected.replace(second);
            drop(first_half);
            Ok::<_, std::io::Error>(line)
        };

        let (answered, line) = tokio::join!(list_forwarded(&proxy), replaced);

        assert!(line?.contains("tools/list"));
        let refusal = answered.expect_err("the second server answers nothing");
        assert!(
            refusal.message.contains("did not answer"),
            "{}",
            refusal.message
        );
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(1) + super::FORWARD_ANSWER_GRACE,
            "both sends end within the budget of one request"
        );
        Ok(())
    }

    /// A client that stops waiting for a request ends its forward at once, and the server
    /// receives the cancellation of that request.
    #[tokio::test]
    async fn a_request_its_client_ends_is_cancelled_on_the_server() -> TestResult {
        let directory = tempfile::tempdir()?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        let (running, upstream_silent) = direct_upstream();
        {
            let mut slot = proxy.upstream.lock().await;
            slot.connected = Some(Upstream {
                running,
                generation: 0,
            });
            slot.generation_next = 1;
        }
        let ended = tokio_util::sync::CancellationToken::new();
        let forward = Box::pin(crate::blocking::answering(
            ended.clone(),
            proxy.forward(super::list_tools_request(None), |_answer| {
                None::<ListToolsResult>
            }),
        ));
        let mut received = tokio::io::BufReader::new(upstream_silent).lines();
        let server = async {
            let request = received.next_line().await?.ok_or("the request")?;
            ended.cancel();
            let cancellation = received.next_line().await?.ok_or("the cancellation")?;
            Ok::<_, Box<dyn std::error::Error>>((request, cancellation))
        };
        let (answered, lines) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(forward, server)
        })
        .await?;
        assert!(answered.is_err(), "a cancelled forward answers nothing");
        let (request, cancellation) = lines?;
        let request: serde_json::Value = serde_json::from_str(&request)?;
        let cancellation: serde_json::Value = serde_json::from_str(&cancellation)?;
        assert_eq!(
            cancellation["method"],
            json!("notifications/cancelled"),
            "{cancellation}"
        );
        assert_eq!(
            cancellation["params"]["requestId"], request["id"],
            "{cancellation}"
        );
        Ok(())
    }

    /// An answer that runs past its deadline cancels the request it forwarded on the server.
    #[tokio::test]
    async fn a_request_forwarded_past_its_deadline_is_cancelled_on_the_server() -> TestResult {
        let directory = tempfile::tempdir()?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        let (running, upstream_silent) = direct_upstream();
        {
            let mut slot = proxy.upstream.lock().await;
            slot.connected = Some(Upstream {
                running,
                generation: 0,
            });
            slot.generation_next = 1;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
        let forward = Box::pin(crate::blocking::answering_until(
            deadline,
            proxy.forward(super::list_tools_request(None), |_answer| {
                None::<ListToolsResult>
            }),
        ));

        let answered = tokio::time::timeout(Duration::from_secs(10), forward).await?;

        assert!(answered.is_none(), "the deadline ended the answer");
        let mut received = tokio::io::BufReader::new(upstream_silent).lines();
        let request = received.next_line().await?.ok_or("the request")?;
        let request: serde_json::Value = serde_json::from_str(&request)?;
        let cancellation = tokio::time::timeout(Duration::from_secs(10), received.next_line());
        let cancellation = cancellation.await??.ok_or("the cancellation")?;
        let cancellation: serde_json::Value = serde_json::from_str(&cancellation)?;
        assert_eq!(cancellation["method"], json!("notifications/cancelled"));
        assert_eq!(
            cancellation["params"]["requestId"], request["id"],
            "{cancellation}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn mirror_skips_an_upstream_without_negotiated_info() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        let (running, _upstream_alive) = direct_upstream();
        proxy.mirror_advertised(&running);
        assert!(
            proxy.lock_advertised().is_none(),
            "an upstream without negotiated info must not be mirrored"
        );
    }

    #[test]
    fn poisoned_advertised_lock_still_serves_info() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        let poisoner = proxy.clone();
        std::thread::spawn(move || {
            let _guard = poisoner
                .advertised
                .lock()
                .expect("the first lock of a fresh proxy must succeed");
            panic!("poison the advertised lock");
        })
        .join()
        .expect_err("the poisoning thread must end by panic");
        assert!(
            proxy.advertised.lock().is_err(),
            "the lock must be poisoned for the recovery arm to matter"
        );
        assert_eq!(proxy.advertised_info().server_info.name, "rift");
        *proxy.lock_advertised() =
            Some(initial_info(&test_identity(), "").with_instructions("recovered"));
        assert_eq!(
            proxy.advertised_info().instructions.as_deref(),
            Some("recovered")
        );
    }

    /// The probe runs on the blocking pool: on a single-threaded runtime,
    /// another task completes while a probe still blocks, and that task is
    /// what releases the probe.
    #[tokio::test(flavor = "current_thread")]
    async fn a_probe_that_blocks_leaves_the_runtime_free() -> TestResult {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let probing = super::probed_with(std::path::Path::new("."), move |_root| {
            match released.recv_timeout(Duration::from_secs(5)) {
                Ok(()) => ServerPresence::Absent,
                Err(_) => ServerPresence::Stale(StaleReason::DocumentUnreadable),
            }
        });
        let releasing = async { release.send(()) };
        let (presence, sent) = tokio::join!(probing, releasing);
        sent?;
        assert!(
            matches!(presence, ServerPresence::Absent),
            "the runtime released the probe while it blocked: {presence:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn adopt_treats_an_unanswering_recorded_server_as_stale() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        let port = {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            listener.local_addr()?.port()
        };
        guard.publish(&recorded_lock(port))?;
        assert!(
            adopt_serving(
                directory.path(),
                &test_identity(),
                &mut Replacement::default()
            )
            .await?
            .is_none(),
            "a recorded server that answers nothing must be treated as stale"
        );
        Ok(())
    }

    /// Only the place permanently held by main ends admission (#2072).
    #[tokio::test]
    async fn a_single_workspace_limit_ends_adoption_after_one_request() -> TestResult {
        workspace_limit_adoption(crate::http::WorkspaceRefusal::MainOnly, true).await
    }

    #[tokio::test]
    async fn a_busy_single_workspace_keeps_adoption_retryable() -> TestResult {
        workspace_limit_adoption(
            crate::http::WorkspaceRefusal::Limit { limit: 1, held: 1 },
            false,
        )
        .await
    }

    async fn workspace_limit_adoption(
        refusal: crate::http::WorkspaceRefusal,
        final_refusal: bool,
    ) -> TestResult {
        let directory = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let requests = Arc::new(AtomicUsize::new(0));
        let received = Arc::clone(&requests);
        let router = axum::Router::new().route(
            crate::http::MCP_PATH,
            axum::routing::post(move || {
                received.fetch_add(1, AtomicOrdering::SeqCst);
                async move { refusal.response() }
            }),
        );
        let served = tokio::spawn(async move { axum::serve(listener, router).await });
        let lock = recorded_lock(port);
        let answer = super::adopt_presence(
            directory.path(),
            ServerPresence::Serving(Box::new(lock)),
            &test_identity(),
            &mut Replacement::default(),
        )
        .await;
        if final_refusal {
            let refused = answer.expect_err("the client receives the admission refusal");
            assert_eq!(refused.slug(), errors::server::read_invalid::SLUG);
            assert_eq!(
                refused.to_string(),
                super::http_client::workspace_limit_error(refusal).to_string()
            );
        } else {
            assert!(
                answer?.is_none(),
                "a busy worktree leaves discovery retryable"
            );
        }
        assert_eq!(requests.load(AtomicOrdering::SeqCst), 1);
        served.abort();
        Ok(())
    }

    /// A retained worktree lease cannot turn a broken Git entry into a starting server (#2025).
    #[tokio::test]
    async fn a_broken_worktree_refuses_before_reading_its_held_election() -> TestResult {
        let parent = tempfile::tempdir()?;
        let main = parent.path().join("main");
        let linked = parent.path().join("linked");
        std::fs::create_dir(&main)?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(&main, "add source");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("worktree path")?,
                "HEAD",
            ],
        );
        let _held = claim(&linked)?;
        // The held election lies inside the main checkout, and Windows does not move a
        // folder with an open file. Break the link to it instead.
        std::fs::write(linked.join(".git"), "gitdir: missing/worktrees/linked\n")?;
        let refusal = super::observed(&linked)
            .await
            .expect_err("broken repository");
        assert_eq!(refusal.slug(), errors::server::read_invalid::SLUG);
        assert!(refusal.to_string().contains("git worktree repair"));
        Ok(())
    }

    #[tokio::test]
    async fn a_present_git_target_keeps_observation_retryable() -> TestResult {
        let directory = tempfile::tempdir()?;
        std::fs::create_dir(directory.path().join("git-state"))?;
        std::fs::write(directory.path().join(".git"), "gitdir: git-state\n")?;
        super::observed(directory.path()).await?;
        Ok(())
    }

    /// Another starter holds the election without a document: the connect spawns nothing
    /// and waits for that holder's document, refusing once the start window closes.
    #[tokio::test(start_paused = true)]
    async fn connect_spawns_nothing_while_another_starter_holds_the_election() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = claim(directory.path())?;
        let refusal = connect_upstream(directory.path(), &test_identity())
            .await
            .expect_err("a holder that never publishes must exhaust the start window")
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert_unpublished_refusal(&refusal);
        Ok(())
    }

    /// A server whose `server.json` was deleted is not reported as building, with its
    /// `server.pid` in place and without it, although it writes its databases meanwhile. The
    /// refusal says what is known, and the caller resends before it stops the server.
    #[tokio::test(start_paused = true)]
    async fn a_holder_without_its_document_refuses_with_what_is_known() -> TestResult {
        for deleted in [&["server.json"][..], &["server.json", "server.pid"]] {
            holder_refuses_without(deleted).await?;
        }
        Ok(())
    }

    /// One start window beside a holder that published and lost the `deleted` files.
    async fn holder_refuses_without(deleted: &[&str]) -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        guard.publish(&recorded_lock(listener.local_addr()?.port()))?;
        let state = directory.path().join(".rift");
        for file in deleted {
            std::fs::remove_file(state.join(file))?;
        }
        let writing = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            std::fs::write(state.join("metrics-wal"), b"a record the server wrote")
        };
        let identity = test_identity();
        let (refusal, written) =
            tokio::join!(connect_upstream(directory.path(), &identity), writing);
        written?;
        let refusal = refusal
            .expect_err("a server no document names is not reached")
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        assert_unpublished_refusal(&refusal);
        Ok(())
    }

    /// A server still building its first index has published no lock
    /// document, so no identity is read and nothing asks it to stop.
    #[tokio::test]
    async fn a_building_server_is_never_asked_to_stop() -> TestResult {
        let directory = tempfile::tempdir()?;
        let mut replacement = Replacement::default();
        let adopted = super::adopt_presence(
            directory.path(),
            ServerPresence::Starting,
            &identity("999.0.0"),
            &mut replacement,
        )
        .await?;
        assert!(adopted.is_none());
        assert!(!replacement.is_asked());
        Ok(())
    }

    /// A launch failure reaches the client before the start poll.
    #[tokio::test(start_paused = true)]
    async fn connect_reports_a_spawn_that_cannot_launch_and_still_polls() -> TestResult {
        let directory = tempfile::tempdir()?;
        let missing = directory.path().join("missing");
        let started = tokio::time::Instant::now();
        let error = connect_upstream(&missing, &test_identity())
            .await
            .expect_err("the child cannot enter a missing folder");
        assert!(started.elapsed() < super::START_WAIT_MAX);
        assert_eq!(error.slug(), errors::cli::server_spawn_failed::SLUG);
        let refusal = error.mcp().tool_error(wire::ErrorPhase::Read);
        assert_eq!(refusal.code, crate::failure::RIFT_ERROR_CODE);
        let data: wire::ErrorData = serde_json::from_value(refusal.data.ok_or("wire data")?)?;
        assert_eq!(data.code, wire::ErrorCode::InternalError);
        assert_eq!(data.retry, wire::RetryDirective::SameRequest);
        assert!(
            refusal
                .message
                .contains("the rift server process could not be started"),
            "{}",
            refusal.message
        );
        Ok(())
    }

    /// #2066: adoption returns the first terminal storage failure without a startup poll.
    #[tokio::test]
    async fn adoption_returns_a_storage_refusal_after_one_connection() -> TestResult {
        let directory = tempfile::tempdir()?;
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&posts);
        let response = || async {
            use axum::response::IntoResponse as _;
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                [(crate::storage::refusal::STORAGE_REFUSAL_HEADER, "database")],
                json!({"database": "metrics", "path": "metrics", "cause": "access denied"})
                    .to_string(),
            )
                .into_response()
        };
        let router = axum::Router::new()
            .route(
                crate::http::MCP_PATH,
                axum::routing::post(move || {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    response()
                }),
            )
            .route(crate::http::STATUS_PATH, axum::routing::get(response));
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let lock = recorded_lock(listener.local_addr()?.port());
        let task = tokio::spawn(async move { axum::serve(listener, router).await });
        let result = super::adopt_presence(
            directory.path(),
            crate::election::ServerPresence::Serving(Box::new(lock)),
            &test_identity(),
            &mut super::Replacement::default(),
        )
        .await;
        task.abort();
        let error = result.err().ok_or("a terminal storage refusal")?;
        assert_eq!(error.slug(), errors::index::database_failed::SLUG);
        assert!(
            rift_error::causes(&error)
                .iter()
                .any(|cause| cause.contains("access denied"))
        );
        assert_eq!(posts.load(std::sync::atomic::Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_moved_local_root_is_adopted_as_absent() -> TestResult {
        let directory = tempfile::tempdir()?;
        let mut lock = recorded_lock(12000);
        lock.root = Some(directory.path().join("previous"));
        lock.namespace = Some(rift_protocol::identity::SymbolNamespace::Local);
        let adopted = super::adopt_presence_for_owner(
            directory.path(),
            &rift_protocol::identity::SymbolNamespace::Local,
            ServerPresence::Serving(Box::new(lock)),
            &test_identity(),
            &mut super::Replacement::default(),
        )
        .await?;
        assert!(adopted.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn connect_attempt_times_out_against_a_silent_server() -> TestResult {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let lock = recorded_lock(listener.local_addr()?.port());
        let failure = connect_recorded(&lock, Duration::from_millis(50))
            .await
            .expect_err("a server that accepts and answers nothing must time out");
        assert!(
            failure.slug().as_str() == "rift.mcp.proxy_initialization_failed"
                && failure.to_string().contains("deadline has elapsed"),
            "{failure:?}"
        );
        drop(listener);
        Ok(())
    }

    #[tokio::test]
    async fn task_error_preserves_the_join_source() {
        let task = tokio::spawn(async { panic!("test join failure") });
        let join = task.await.expect_err("test task must fail");
        let error = quit_reason_result(QuitReason::JoinError(join))
            .expect_err("join error quit reason must fail");
        assert_eq!(error.slug(), errors::mcp::proxy_task_failed::SLUG);
        assert!(error.to_string().contains("MCP proxy service task failed"));
        assert!(std::error::Error::source(&error).is_some());
    }

    #[tokio::test]
    async fn closed_transport_fails_initialization() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let (server_transport, client_transport) = tokio::io::duplex(1024);
        drop(client_transport);
        let error = Box::pin(serve_connection(
            RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default()),
            server_transport,
        ))
        .await
        .expect_err("a closed transport must fail initialization");
        assert_eq!(error.slug(), errors::mcp::proxy_initialization_failed::SLUG);
    }

    #[tokio::test]
    async fn tool_diagnostics_correlate_proxy_and_server_requests() -> TestResult {
        use rmcp::ServiceExt as _;

        // Issue #483 needs the request still awaiting an answer to retain its IDs.
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift=info,rift_mcp=debug,rift_server=debug,rift_index=info")
            .install()?;
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        let server = crate::server::RiftMcp::build_settled(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
        )
        .await?;
        let (server_transport, upstream_transport) = tokio::io::duplex(64 * 1024);
        let (serving, upstream) =
            tokio::join!(server.serve(server_transport), ().serve(upstream_transport));
        let serving = serving?;
        let upstream = upstream?;
        // Advance the upstream's IDs so matching the downstream ID cannot pass by chance.
        upstream.list_tools(None).await?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        {
            let mut slot = proxy.upstream.lock().await;
            slot.connected = Some(Upstream {
                running: upstream,
                generation: 0,
            });
            slot.generation_next = 1;
        }
        let (proxy_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let (forwarding, client) =
            tokio::join!(proxy.serve(proxy_transport), ().serve(client_transport));
        let forwarding = forwarding?;
        let client = client?;
        let params = super::CallToolRequestParams::new("search").with_arguments(
            serde_json::from_value(json!({"query": "ASK { ?symbol :name 'zzdiagnosticsecret' }"}))?,
        );
        let request = super::ClientRequest::CallToolRequest(super::CallToolRequest::new(params));
        let handle = client
            .send_cancellable_request(request, super::PeerRequestOptions::default())
            .await?;
        let request_id = handle.id.to_string();
        let result = handle.await_response().await?;
        let ServerResult::CallToolResult(result) = result else {
            return Err("search must return a tool result".into());
        };
        assert_ne!(result.is_error, Some(true));
        let invalid = client
            .call_tool(super::CallToolRequestParams::new("symbols").with_arguments(
                serde_json::from_value(json!({"path": "../outside.rs", "position": 0}))?,
            ))
            .await?;
        assert_eq!(invalid.is_error, Some(true), "{invalid:?}");
        assert!(
            invalid
                .content
                .first()
                .and_then(|block| block.as_text())
                .is_some_and(|block| block.text.starts_with("error - invalid request\n")),
            "an invalid path has a concise refusal heading: {invalid:?}"
        );
        assert_eq!(
            invalid
                .meta
                .as_ref()
                .and_then(|meta| meta.0.get("rift/error"))
                .and_then(|error| error["code"].as_str()),
            Some("invalid_request"),
            "the proxy keeps the typed refusal code in client metadata: {invalid:?}"
        );
        assert_tool_diagnostics(&drain.queued_records(), &request_id)?;
        client.cancel().await?;
        forwarding.cancel().await?;
        serving.cancel().await?;
        Ok(())
    }

    /// Whether `record` was emitted inside the `span` that served `request_id` for the
    /// `search` tool: its `root_span` member names that span and
    /// carries both fields.
    ///
    /// The member is the span the record was emitted in, read from the subscriber's span
    /// stack when the event fired. A record a background lane's task emits while the
    /// request waits carries the lane's root span or none, never this one.
    fn emitted_in(record: &rift_tracing::LogRecord, span: &str, request_id: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(record.fields()).is_ok_and(|fields| {
            let root = &fields["root_span"];
            root["name"] == span
                && root["fields"]["request_id"] == request_id
                && root["fields"]["tool"] == "search"
        })
    }

    /// The `request_id` of the `mcp.forward` span the record of `message` was emitted in
    /// for the `search` tool, once the forward recorded it.
    fn forward_request_id(records: &[rift_tracing::LogRecord], message: &str) -> Option<String> {
        records.iter().find_map(|record| {
            let fields = serde_json::from_str::<serde_json::Value>(record.fields()).ok()?;
            let root = &fields["root_span"];
            (record.message() == message
                && root["name"] == "mcp.forward"
                && root["fields"]["tool"] == "search")
                .then(|| root["fields"]["request_id"].as_str().map(str::to_owned))
                .flatten()
        })
    }

    /// The proxy's forward of the caller's `caller_id` and the server's request carry one
    /// `request_id`, the id the server's `mcp.request` span carries, and the caller's id
    /// is not it; `is_error=false` maps to the `is_error` field `"false"`.
    fn assert_tool_diagnostics(records: &[rift_tracing::LogRecord], caller_id: &str) -> TestResult {
        let server_id = forward_request_id(records, "forwarded request awaiting response")
            .ok_or("the proxy records the active forward under the server's request id")?;
        assert_ne!(
            server_id, caller_id,
            "the forwarding span carries the id the server sees, not the caller's"
        );
        let forwarded = records
            .iter()
            .find(|record| record.message() == "forwarded request awaiting response")
            .ok_or("the proxy records its pending request")?;
        let fields: serde_json::Value = serde_json::from_str(forwarded.fields())?;
        assert_eq!(
            fields["root_span"]["fields"]["caller_request_id"],
            caller_id
        );
        assert_forward_joins_server_request(records, &server_id)?;
        for event in [
            "tool request started",
            "worker admission started",
            "worker admitted",
            "request capture compared with publication",
            "tool request completed",
        ] {
            assert!(
                records.iter().any(|record| {
                    record.message() == event && emitted_in(record, "mcp.request", &server_id)
                }),
                "the server event retains the forwarded request id: {event}\n{records:#?}"
            );
        }
        let completed = |record: &rift_tracing::LogRecord, is_error: &str| {
            record.message() == "tool request completed"
                && serde_json::from_str::<serde_json::Value>(record.fields())
                    .is_ok_and(|fields| fields["is_error"] == is_error)
        };
        assert!(
            records.iter().any(|record| {
                completed(record, "false") && emitted_in(record, "mcp.request", &server_id)
            }),
            "the forwarded search completes without an error: {records:#?}"
        );
        assert!(records.iter().any(|record| completed(record, "true")));
        assert!(
            !records.iter().any(|record| {
                [
                    record.target(),
                    record.component(),
                    record.operation(),
                    record.message(),
                    record.fields(),
                ]
                .iter()
                .any(|text| text.contains("zzdiagnosticsecret"))
            }),
            "request arguments stay out of diagnostics: {records:#?}"
        );
        Ok(())
    }

    /// The root span's `request_id` is what a printed line and the failure window group
    /// records of one request by. The `mcp.forward` records after the send, and its close
    /// record, carry `server_id`, the `request_id` of the server's `mcp.request` span, so
    /// the proxy's lines and the server's join one request group.
    fn assert_forward_joins_server_request(
        records: &[rift_tracing::LogRecord],
        server_id: &str,
    ) -> TestResult {
        assert_eq!(
            forward_request_id(records, "forwarded request completed").as_deref(),
            Some(server_id),
            "the forward's record after the answer carries the server's request id"
        );
        let forward = records
            .iter()
            .filter_map(|record| {
                serde_json::from_str::<serde_json::Value>(record.fields())
                    .ok()
                    .filter(|fields| {
                        record.message() == "mcp.forward" && fields["span"] == "closed"
                    })
            })
            .find(|fields| fields["tool"] == "search")
            .ok_or_else(|| format!("the proxy closes the forwarding span: {records:#?}"))?;
        assert_eq!(
            forward["request_id"], server_id,
            "the forwarding span closes under the server's request id: {forward}"
        );
        assert!(
            records.iter().any(|record| {
                record.message() == "tool request completed"
                    && emitted_in(record, "mcp.request", server_id)
            }),
            "the server's request span carries the id the forwarding span carries: \
             {records:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_client_ends_the_connection_cleanly() {
        use rmcp::ServiceExt as _;
        let directory = tempfile::tempdir().expect("temporary directory");
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let connection = tokio::spawn(serve_connection(
            RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default()),
            server_transport,
        ));
        let client = ().serve(client_transport).await.expect("client must initialize");
        let advertised = client.peer_info().expect("server info must be advertised");
        assert_eq!(
            advertised
                .server_info
                .as_ref()
                .expect("implementation identity must be advertised")
                .name,
            "rift"
        );
        client.cancel().await.expect("client must cancel");
        connection
            .await
            .expect("serve task must join")
            .expect("a cancelled client must end the connection cleanly");
    }

    /// An upstream that lists two tools over two pages, each with an output
    /// schema, and answers a call with structured content, as the shared
    /// server does.
    #[derive(Clone)]
    struct StructuredUpstream {
        root: String,
    }

    const SECOND_PAGE_CURSOR: &str = "second-page";
    /// A resource the upstream answers with compact text and JSON.
    const TWO_CONTENT_URI: &str = "rift://map";
    /// A resource the upstream answers with JSON alone.
    const JSON_ONLY_URI: &str = "rift://json-only";

    fn upstream_tool(name: &'static str) -> Tool {
        let object = |value: serde_json::Value| -> JsonObject {
            serde_json::from_value(value).expect("test schema must be a JSON object")
        };
        Tool::new(name, "an upstream tool", object(json!({"type": "object"})))
            .with_raw_output_schema(object(json!({"type": "object"})).into())
    }

    fn upstream_skill() -> rmcp::model::Skill {
        rmcp::model::Skill::new(
            "skill://rift/SKILL.md",
            rmcp::model::SkillFrontmatter::new("rift", "Read code through Rift"),
            rmcp::model::SkillResources::Files(vec![rmcp::model::SkillResource::from_bytes(
                "skill://rift/SKILL.md",
                b"# Rift\n",
            )]),
        )
    }

    fn upstream_candidates(root: &str) -> CallToolResponse {
        let response = crate::server::candidates::SearchCandidateResponse {
            text_revision: None,
            root: root.to_owned(),
            namespace: rift_protocol::identity::SymbolNamespace::Local,
            view: rift_protocol::symbol_read::CapturedView {
                id: rift_protocol::symbol_read::CapturedViewId::parse("claims.primary")
                    .expect("a captured fixture view"),
                expires_at: "2099-01-01T00:00:00Z".to_owned(),
            },
            revision: None,
            inputs: rift_server::SearchCandidateInputs::default(),
            ranking: rift_protocol::configuration::RankingConfiguration::default(),
            global: None,
        };
        crate::server::candidates::candidate_part(
            &response.view,
            0,
            &serde_json::to_vec(&response).expect("typed candidate response"),
            crate::transport::ANSWER_BYTES_MAX,
            &response.root,
        )
        .expect("candidate part")
        .0
        .with_meta(Some(
            serde_json::from_value(json!({
                crate::server::candidates::RETRIEVAL_PUBLICATION_KEY: {"state":"unread"}
            }))
            .expect("candidate publication"),
        ))
        .into()
    }

    impl rmcp::ServerHandler for StructuredUpstream {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            rmcp::model::ServerConfig::new(
                ServerCapabilities::builder()
                    .enable_tools()
                    .enable_resources()
                    .enable_skills()
                    .build(),
            )
        }

        fn list_skills(
            &self,
            request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<rmcp::model::ListSkillsResult, ErrorData>> {
            if request.and_then(|page| page.cursor).as_deref() == Some(SECOND_PAGE_CURSOR) {
                return std::future::ready(Ok(rmcp::model::ListSkillsResult::with_all_items(
                    Vec::new(),
                )));
            }
            let mut first = rmcp::model::ListSkillsResult::with_all_items(vec![upstream_skill()]);
            first.next_cursor = Some(SECOND_PAGE_CURSOR.to_owned());
            std::future::ready(Ok(first))
        }

        fn get_skill(
            &self,
            request: rmcp::model::GetSkillRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<rmcp::model::GetSkillResult, ErrorData>> {
            std::future::ready(if request.uri == "skill://rift/SKILL.md" {
                Ok(rmcp::model::GetSkillResult::new(upstream_skill()))
            } else {
                Err(ErrorData::invalid_params("unknown skill", None))
            })
        }

        fn read_resource(
            &self,
            request: ReadResourceRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ReadResourceResponse, ErrorData>> {
            let uri = request.uri.as_str();
            std::future::ready(match uri {
                "skill://rift/SKILL.md" => Ok(ReadResourceResult::new(vec![
                    ResourceContents::text("# Rift\n", uri).with_mime_type("text/markdown"),
                ])
                .into()),
                TWO_CONTENT_URI => Ok(ReadResourceResult::new(vec![
                    ResourceContents::text("map 3f9a1c2e", uri).with_mime_type("text/plain"),
                    ResourceContents::text("{\"revision\":\"3f9a1c2e\"}", uri)
                        .with_mime_type("application/json"),
                ])
                .into()),
                JSON_ONLY_URI => Ok(ReadResourceResult::new(vec![
                    ResourceContents::text("{}", uri).with_mime_type("application/json"),
                ])
                .into()),
                other => Err(ErrorData::invalid_params(
                    format!("no resource is published at {other:?}"),
                    None,
                )),
            })
        }

        fn list_tools(
            &self,
            request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
            let second = request
                .and_then(|page| page.cursor)
                .is_some_and(|cursor| cursor == SECOND_PAGE_CURSOR);
            if second {
                return std::future::ready(Ok(ListToolsResult::with_all_items(vec![
                    upstream_tool("symbols"),
                ])));
            }
            let mut first = ListToolsResult::with_all_items(vec![upstream_tool("search")]);
            first.next_cursor = Some(SECOND_PAGE_CURSOR.to_owned());
            std::future::ready(Ok(first))
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> {
            std::future::ready(match request.name.as_ref() {
                "search_package" => Ok(CallToolResult::structured(json!(true)).into()),
                "search_candidates" => Ok(upstream_candidates(&self.root)),
                "search_retrieval"
                    if request
                        .arguments
                        .as_ref()
                        .and_then(|arguments| arguments.get("pattern"))
                        .is_some_and(|pattern| pattern.as_str() == Some("plain")) =>
                {
                    Ok(
                        CallToolResult::success(vec![rmcp::model::ContentBlock::text("plain")])
                            .with_meta(Some(search_retrieval_meta(&[])))
                            .into(),
                    )
                }
                "search_retrieval" => {
                    let arguments = request.arguments.expect("search arguments");
                    assert_eq!(arguments["scope"], "local");
                    let pattern = arguments["pattern"].as_str().expect("search pattern");
                    if pattern == "refused" {
                        let answer = rift_protocol::search_read::SearchReadResult::Unavailable(
                            rift_protocol::search_read::SearchUnavailable::Unavailable {
                                reason: rift_protocol::symbol_read::SymbolUnavailableReason::NoResultsFound,
                                view: None,
                                warnings: Vec::new(),
                            },
                        );
                        return std::future::ready(Ok(CallToolResult::structured(
                            serde_json::to_value(answer).expect("retrieval result"),
                        )
                        .with_meta(Some(
                            serde_json::from_value(json!({
                            crate::server::candidates::RETRIEVAL_PUBLICATION_KEY: {"state":"unread"}
                            }))
                            .expect("retrieval publication"),
                        ))
                        .into()));
                    }
                    if pattern == "waiting" {
                        return std::future::ready(
                            errors::server::read_unavailable()
                                .operation("current workspace read")
                                .detail("indexing: publishing file rows")
                                .mcp()
                                .tool_failure(wire::ErrorPhase::Read)
                                .into_call_tool_result(),
                        );
                    }
                    assert_eq!(pattern, "beacon");
                    let answer: rift_protocol::search_read::SearchReadResult = serde_json::from_value(json!({
                        "results": [{"hit":{"target":"symbol", "symbol":{
                            "fqdn":"rift://symbol/rust/app#beacon", "language":"rust", "name":"beacon", "kind":"function"
                        }}, "path":"lib.rs", "source":"fn beacon() {}", "range":{"start":0,"end":14}, "line":1}],
                        "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 10}
                    })).expect("typed latest search result");
                    let meta = search_retrieval_meta(&[None]);
                    Ok(CallToolResult::structured(
                        serde_json::to_value(answer).expect("search result"),
                    )
                    .with_meta(Some(meta))
                    .into())
                }
                "search" => Ok(CallToolResult::structured(json!({
                    "answer": {"result":"bindings", "variables":["symbol"], "bindings":[]},
                    "total": 0,
                    "page": 1,
                    "pages": 0
                }))
                .into()),
                "failing" => Ok(CallToolResult::structured_error(json!({"code": "failed"})).into()),
                other => Err(ErrorData::invalid_params(
                    format!("unknown tool {other}"),
                    None,
                )),
            })
        }
    }

    struct ComparisonClient;

    impl rmcp::ServerHandler for ComparisonClient {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            rmcp::model::ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        fn call_tool(
            &self,
            _: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> {
            let client = context.meta.get(super::COMPARISON_CLIENT);
            std::future::ready(Ok(
                CallToolResult::structured(json!({"client": client})).into()
            ))
        }
    }

    async fn forwarded_comparison(request: CallToolRequestParams) -> TestResult {
        use rmcp::ServiceExt as _;
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}")?;
        rift_history::fixture::commit_all(&root, "beacon");
        let state = super::serving_state_directory(&root);
        std::fs::create_dir_all(&state)?;
        let (left, right) = tokio::io::duplex(64 * 1024);
        let (upstream, running) = tokio::join!(
            Box::pin(ComparisonClient.serve(left)),
            Box::pin(().serve(right))
        );
        let _upstream = upstream?;
        let (mut client, connection) =
            super::proxied_client(&root, test_identity(), running?, vec![])
                .await
                .map_err(|error| error.to_string())?;
        let result = client.call_tool(request).await?;
        let value = result.structured_content.ok_or("structured answer")?;
        let name = value["client"]
            .as_str()
            .ok_or("missing comparison client")?;
        assert!(name.starts_with("rift-client-"));
        let path = state.join(name);
        {
            // Neither process needs to know where the other keeps temporary files.
            let file = crate::election::open_regular_file(&path)?;
            assert!(matches!(
                file.try_lock_shared(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        }
        client.close().await?;
        tokio::time::timeout(Duration::from_secs(10), connection).await???;
        assert!(!path.try_exists()?);
        Ok(())
    }

    #[tokio::test]
    async fn stored_answers_forward_the_client_of_a_change_inside_service_search() -> TestResult {
        let query = r#"SELECT ?symbol {
            SERVICE :search {
                ?hit :change '{"from":{"revision":"baseline"},"to":{"revision":"HEAD"}}'^^rdf:JSON;
                     :symbol ?symbol .
            }
        }"#;
        Box::pin(forwarded_comparison(tool_call(
            "search",
            &json!({"query":query}),
        )))
        .await
    }

    #[tokio::test]
    async fn stored_answers_share_the_client_lock_outside_the_temporary_directory() -> TestResult {
        let request = tool_call(
            "change",
            &json!({"from":"revision=baseline", "to":"revision=HEAD"}),
        );
        Box::pin(forwarded_comparison(request)).await
    }

    /// A downstream client talking to a proxy under `output`, whose upstream
    /// is [`StructuredUpstream`]. The fields keep the connection tasks alive.
    struct ProxiedClient {
        client: RunningService<RoleClient, ()>,
        _upstream: RunningService<RoleServer, StructuredUpstream>,
        _connection: tokio::task::JoinHandle<Result<(), rift_error::RiftError>>,
        _directory: tempfile::TempDir,
    }

    async fn proxied_client(output: OutputPolicy) -> TestResult<ProxiedClient> {
        use rmcp::ServiceExt as _;
        let directory = tempfile::tempdir()?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), output);
        let (upstream_client_half, upstream_server_half) = tokio::io::duplex(64 * 1024);
        // Each rmcp handshake future is about 4,900 bytes on aarch64; boxed, the three of
        // them stay out of every test that awaits this fixture.
        let (running, upstream) = tokio::join!(
            Box::pin(().serve(upstream_client_half)),
            Box::pin(
                StructuredUpstream {
                    root: directory
                        .path()
                        .canonicalize()?
                        .to_string_lossy()
                        .into_owned(),
                }
                .serve(upstream_server_half),
            )
        );
        {
            let mut slot = proxy.upstream.lock().await;
            slot.connected = Some(Upstream {
                running: running?,
                generation: 0,
            });
            slot.generation_next = 1;
        }
        let (proxy_half, client_half) = tokio::io::duplex(64 * 1024);
        let connection = tokio::spawn(serve_connection(proxy, proxy_half));
        Ok(ProxiedClient {
            client: Box::pin(().serve(client_half)).await?,
            _upstream: upstream?,
            _connection: connection,
            _directory: directory,
        })
    }

    fn search_retrieval_meta(
        revisions: &[Option<rift_protocol::revision::Revision>],
    ) -> rmcp::model::MetaObject {
        let mut result = CallToolResult::structured(json!({}));
        crate::server::candidates::set_retrieval_publication(
            &mut result,
            &rift_protocol::context::PublicationAgreement::Unread,
            revisions,
        );
        let mut meta = result.meta.expect("retrieval publication");
        meta.insert("traceparent".to_owned(), json!("selected-search"));
        meta
    }

    #[tokio::test]
    async fn forwarded_results_carry_server_info() -> TestResult {
        let proxied = proxied_client(OutputPolicy::All).await?;
        let client = &proxied.client;
        let results = [
            serde_json::to_value(client.list_tools(None).await?)?,
            serde_json::to_value(
                client
                    .call_tool(CallToolRequestParams::new("search"))
                    .await?,
            )?,
            serde_json::to_value(
                client
                    .call_tool(CallToolRequestParams::new("failing"))
                    .await?,
            )?,
            serde_json::to_value(
                client
                    .read_resource(ReadResourceRequestParams::new(TWO_CONTENT_URI))
                    .await?,
            )?,
            serde_json::to_value(client.list_skills(None).await?)?,
            serde_json::to_value(
                client
                    .get_skill(rmcp::model::GetSkillRequestParams::new(
                        "skill://rift/SKILL.md",
                    ))
                    .await?,
            )?,
        ];
        for result in results {
            assert_eq!(
                result["_meta"]["io.modelcontextprotocol/serverInfo"],
                json!({"name": "rift", "version": env!("CARGO_PKG_VERSION")}),
                "{result}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn skills_extension_passes_through_the_proxy_in_both_output_modes() -> TestResult {
        for output in [OutputPolicy::All, OutputPolicy::Text] {
            let proxied = proxied_client(output).await?;
            let client = &proxied.client;
            let info = client.peer_info().ok_or("initialized proxy")?;
            let capabilities = serde_json::to_value(&info.capabilities)?;
            assert_eq!(
                capabilities["extensions"]["io.modelcontextprotocol/skills"],
                json!({})
            );
            assert!(capabilities["resources"].is_object());
            let listed = client.list_skills(None).await?;
            assert_eq!(listed.skills, vec![upstream_skill()]);
            assert_eq!(listed.next_cursor.as_deref(), Some(SECOND_PAGE_CURSOR));
            let next = client
                .list_skills(Some(
                    PaginatedRequestParams::default().with_cursor(listed.next_cursor),
                ))
                .await?;
            assert!(next.skills.is_empty());
            assert!(next.next_cursor.is_none());
            let got = client
                .get_skill(rmcp::model::GetSkillRequestParams::new(
                    "skill://rift/SKILL.md",
                ))
                .await?;
            assert_eq!(got.skill, upstream_skill());
            let read = client
                .read_resource(ReadResourceRequestParams::new("skill://rift/SKILL.md"))
                .await?;
            assert_eq!(
                read.contents,
                vec![
                    ResourceContents::text("# Rift\n", "skill://rift/SKILL.md")
                        .with_mime_type("text/markdown")
                ]
            );
            let error = client
                .get_skill(rmcp::model::GetSkillRequestParams::new(
                    "skill://missing/SKILL.md",
                ))
                .await
                .expect_err("unknown skill");
            let ServiceError::McpError(error) = error else {
                return Err("expected MCP error".into());
            };
            assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        }
        Ok(())
    }

    #[tokio::test]
    async fn text_output_strips_schemas_and_structured_content_through_the_handlers() -> TestResult
    {
        let proxied = proxied_client(OutputPolicy::Text).await?;
        let tools = proxied.client.list_all_tools().await?;
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(names, ["search", "symbols"], "every page must be listed");
        assert!(
            tools.iter().all(|tool| tool.output_schema.is_none()),
            "text output must list no output schema on any page: {tools:?}"
        );

        let result = proxied
            .client
            .call_tool(CallToolRequestParams::new("search"))
            .await?;
        assert_eq!(result.structured_content, None);
        assert_eq!(result.content.len(), 1, "content must stay: {result:?}");
        assert_eq!(result.is_error, Some(false));
        Ok(())
    }

    #[tokio::test]
    async fn the_proxy_keeps_retrieval_evidence_on_its_peer_connection() -> TestResult {
        let proxied = proxied_client(OutputPolicy::All).await?;
        for name in ["search_candidates", "search_retrieval", "search_package"] {
            let result = proxied
                .client
                .call_tool(CallToolRequestParams::new(name))
                .await;
            let Err(ServiceError::McpError(error)) = result else {
                return Err(
                    format!("{name} must be unavailable to the proxy client: {result:?}").into(),
                );
            };
            assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert_eq!(error.message, format!("unknown tool {name}"));
            assert!(error.data.is_none());
        }
        Ok(())
    }

    /// Every request the proxy forwards lands in `mcp.client.operation.duration`: a tool
    /// answered with `isError` as `tool_error`, an upstream JSON-RPC refusal under its code.
    #[tokio::test]
    async fn each_forwarded_request_records_its_client_operation_duration() -> TestResult {
        use crate::metrics::tests::recorded;

        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let proxied = proxied_client(OutputPolicy::Text).await?;
        proxied.client.list_all_tools().await?;
        proxied
            .client
            .call_tool(CallToolRequestParams::new("search"))
            .await?;
        let failing = proxied
            .client
            .call_tool(CallToolRequestParams::new("failing"))
            .await?;
        assert_eq!(failing.is_error, Some(true));
        let refused = proxied
            .client
            .call_tool(CallToolRequestParams::new("unknown"))
            .await;
        assert!(refused.is_err(), "the upstream refuses an unknown tool");
        let Err(ServiceError::McpError(ref error)) = refused else {
            return Err("an upstream refusal retains its JSON-RPC error".into());
        };
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(error.message, "unknown tool unknown");
        assert!(error.data.is_none());
        proxied
            .client
            .read_resource(ReadResourceRequestParams::new(JSON_ONLY_URI))
            .await?;

        let snapshot = recorder.metrics();
        let name = "mcp.client.operation.duration";
        assert_eq!(
            recorded(&snapshot, name, &[("mcp.method.name", "tools/list")]),
            2,
            "one per listed page: {snapshot:?}"
        );
        assert_eq!(
            recorded(
                &snapshot,
                name,
                &[
                    ("mcp.method.name", "tools/call"),
                    ("gen_ai.tool.name", "search")
                ],
            ),
            1
        );
        assert_eq!(
            recorded(
                &snapshot,
                name,
                &[
                    ("mcp.method.name", "tools/call"),
                    ("error.type", "tool_error")
                ],
            ),
            1,
            "a tool outside the served tools names none"
        );
        assert_eq!(
            recorded(
                &snapshot,
                name,
                &[
                    ("mcp.method.name", "tools/call"),
                    ("error.type", "-32602"),
                    ("rpc.response.status_code", "-32602"),
                ],
            ),
            1
        );
        assert_eq!(
            recorded(&snapshot, name, &[("mcp.method.name", "resources/read")]),
            1
        );
        Ok(())
    }

    /// The media type of every content one read returned.
    fn media_types(result: &ReadResourceResult) -> Vec<Option<&str>> {
        result
            .contents
            .iter()
            .map(|content| match content {
                ResourceContents::TextResourceContents { mime_type, .. } => mime_type.as_deref(),
                other => unreachable!("the upstream answers text, not {other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn text_output_keeps_the_text_content_of_a_resource_read() -> TestResult {
        let proxied = proxied_client(OutputPolicy::Text).await?;
        let result = proxied
            .client
            .read_resource(ReadResourceRequestParams::new(TWO_CONTENT_URI))
            .await?;
        assert_eq!(media_types(&result), [Some("text/plain")]);
        match &result.contents[..] {
            [ResourceContents::TextResourceContents { uri, text, .. }] => {
                assert_eq!(uri, TWO_CONTENT_URI);
                assert_eq!(text, "map 3f9a1c2e");
            }
            other => panic!("one text content must stay, got {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn text_output_keeps_a_resource_that_holds_json_alone() -> TestResult {
        let proxied = proxied_client(OutputPolicy::Text).await?;
        let result = proxied
            .client
            .read_resource(ReadResourceRequestParams::new(JSON_ONLY_URI))
            .await?;
        assert_eq!(media_types(&result), [Some("application/json")]);
        Ok(())
    }

    #[tokio::test]
    async fn a_resource_the_upstream_does_not_publish_stays_refused_through_the_proxy() -> TestResult
    {
        let proxied = proxied_client(OutputPolicy::Text).await?;
        let refused = proxied
            .client
            .read_resource(ReadResourceRequestParams::new("rift://unpublished"))
            .await
            .expect_err("an unpublished resource must be refused");
        assert!(
            format!("{refused:?}").contains("no resource is published at"),
            "the upstream refusal must reach the client: {refused:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_tool_the_upstream_does_not_serve_stays_refused_through_the_proxy() -> TestResult {
        let proxied = proxied_client(OutputPolicy::Text).await?;
        let refused = proxied
            .client
            .call_tool(CallToolRequestParams::new("unserved"))
            .await
            .expect_err("an unserved tool must be refused");
        assert!(
            format!("{refused:?}").contains("unknown tool unserved"),
            "the upstream refusal must reach the client: {refused:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn named_projects_are_refused_before_primary_forwarding() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_mcp=debug")
            .install()?;
        let proxied = proxied_client(OutputPolicy::All).await?;
        let identity = rift_protocol::identity::SymbolAddress::new(
            &rift_protocol::read::Language::from_identity_segment("rust")
                .expect("a canonical fixture language"),
            &rift_protocol::identity::SymbolPath::from_module(vec!["beacon".into()]),
        )
        .expect("a canonical named fixture identity")
        .as_str()
        .to_owned();
        for (tool, arguments) in [
            (
                "symbols",
                json!({"symbol": identity, "source": "rift://source?namespace=local&project=sample&path=lib.rs"}),
            ),
            (
                "search",
                json!({"query": "SELECT ?symbol { SERVICE :search { ?hit :query 'beacon'; :scope 'local@sample'; :symbol ?symbol } }"}),
            ),
        ] {
            let request =
                CallToolRequestParams::new(tool).with_arguments(serde_json::from_value(arguments)?);
            let refused = proxied.client.call_tool(request).await?;
            let (error, identity) = crate::output::completed_failure(&refused)
                .ok_or("an unknown named project never reaches the primary upstream")?;
            assert_eq!(identity, errors::mcp::parameter_invalid::SLUG.as_str());
            assert_eq!(error.code, wire::ErrorCode::InvalidRequest);
            assert_eq!(error.retry, wire::RetryDirective::Never);
        }
        let primary = proxied
            .client
            .call_tool(
                CallToolRequestParams::new("search").with_arguments(serde_json::from_value(
                    json!({"query": "SELECT ?symbol { ?symbol :name 'beacon' }"}),
                )?),
            )
            .await?;
        let primary: rift_protocol::query::QueryToolPage = serde_json::from_value(
            primary
                .structured_content
                .ok_or("primary search returns structured content")?,
        )?;
        assert_eq!(
            primary.answer,
            rift_protocol::query::QueryAnswer::Bindings {
                variables: vec!["symbol".to_owned()],
                bindings: Vec::new()
            }
        );
        assert_eq!((primary.page, primary.pages), (Some(1), Some(0)));
        let records = drain.queued_records();
        let completed = records
            .iter()
            .filter(|record| record.message() == "tool forward completed")
            .map(|record| serde_json::from_str::<serde_json::Value>(record.fields()))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(completed.len(), 3);
        for (fields, tool) in completed[..2].iter().zip(["symbols", "search"]) {
            let operation = &fields["root_span"];
            assert_eq!(operation["name"], "mcp.forward");
            assert_eq!(operation["fields"]["operation"], "tools/call");
            assert_eq!(operation["fields"]["tool"], tool);
            assert!(!operation["fields"]["caller_request_id"].is_null());
            assert_eq!(
                operation["fields"]["error.type"],
                errors::mcp::parameter_invalid::SLUG.as_str()
            );
            assert_eq!(fields["is_error"], "true");
        }
        assert!(completed[2]["root_span"]["fields"]["error.type"].is_null());
        assert_eq!(completed[2]["is_error"], "false");
        Ok(())
    }

    fn named_proxy(
        root: &std::path::Path,
        registered_root: &std::path::Path,
    ) -> TestResult<RiftProxy> {
        let mut saved = rift_protocol::configuration::ProjectsConfiguration::default();
        saved.insert(
            "sample".to_owned(),
            registered_root.to_string_lossy().into_owned(),
        );
        configured_proxy(
            root,
            &saved,
            &rift_protocol::configuration::ServerConfiguration::default(),
        )
    }

    fn configured_proxy(
        root: &std::path::Path,
        projects: &rift_protocol::configuration::ProjectsConfiguration,
        server: &rift_protocol::configuration::ServerConfiguration,
    ) -> TestResult<RiftProxy> {
        let registrations = super::projects::Registrations::accept(root, projects, &[], None)?;
        Ok(RiftProxy::with_configuration(
            root,
            test_identity(),
            OutputPolicy::All,
            server,
            registrations,
        ))
    }

    #[tokio::test]
    async fn a_project_waits_only_for_its_own_held_publication() -> TestResult {
        use rmcp::ServiceExt as _;
        let primary = tempfile::tempdir()?;
        let edited = tempfile::tempdir()?;
        let ready = tempfile::tempdir()?;
        crate::server::hermetic_workspace(
            primary.path(),
            &format!(
                "[projects]\nchanged = '{}'\nstable = '{}'\n",
                edited.path().display(),
                ready.path().display()
            ),
        )?;
        let settings = rift_server::load_configuration(primary.path())?;
        let proxy = configured_proxy(primary.path(), &settings.projects, &settings.server)?;
        let mut serving = Vec::new();
        let mut held = None;
        for (name, tree) in [("", &primary), ("changed", &edited), ("stable", &ready)] {
            if !name.is_empty() {
                crate::server::hermetic_workspace(tree.path(), "")?;
                std::fs::write(
                    tree.path().join("index.ts"),
                    format!("export function {name}() {{}}\n"),
                )?;
            }
            let server = crate::server::RiftMcp::build_settled_unwatched(
                tree.path(),
                rift_index::WorkspaceIndexLimits::default(),
            )
            .await?;
            server.lexical_committed().await?;
            if name == "changed" {
                held = Some((server.clone(), server.hold_fixture().await?));
            } else if name.is_empty() {
                server.publish_preparing_fixture().await?;
            }
            let (half, client) = tokio::io::duplex(64 * 1024);
            let (session, running) =
                tokio::join!(Box::pin(server.serve(half)), Box::pin(().serve(client)));
            serving.push(session?);
            let upstream = Upstream {
                running: running?,
                generation: 0,
            };
            if name.is_empty() {
                proxy.upstream.lock().await.connected = Some(upstream);
            } else {
                proxy
                    .backends
                    .get(name)
                    .ok_or("registered project")?
                    .upstream
                    .lock()
                    .await
                    .connected = Some(upstream);
            }
        }
        let proxy = &proxy;
        let read = |name: &'static str| async move {
            let request = CallToolRequestParams::new("symbols").with_arguments(serde_json::from_value(json!({
                "symbol": format!("rift://symbol/typescript/index#{name}"),
                "source": format!("rift://source?namespace=local&project={name}&worktree=local&path=index.ts")
            }))?);
            let CallToolResponse::Complete(answer) =
                proxy.routed_read(&request).await?.ok_or("routed read")??
            else {
                return Err("complete symbol answer".into());
            };
            assert_ne!(answer.is_error, Some(true), "{answer:?}");
            let value = answer.structured_content.ok_or("symbols")?;
            assert_eq!(value["symbols"][0]["name"], name);
            TestResult::Ok(())
        };
        let (control, publication) = held.ok_or("edited publication")?;
        let mut waiting = Box::pin(read("changed"));
        tokio::select! {
            biased;
            result = &mut waiting => panic!("edited project returned before waiting: {result:?}"),
            () = control.waiting_for_preparation.notified() => {},
        }
        tokio::select! {
            biased;
            result = &mut waiting => panic!("edited project answered during its preparation: {result:?}"),
            result = Box::pin(read("stable")) => result?,
        }
        control.finish_fixture(publication).await;
        waiting.await?;
        for service in serving {
            service.cancel().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_registered_project_with_a_published_index_stays_readable_while_root_prepares_again()
    -> TestResult {
        use rmcp::ServiceExt as _;
        let primary = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        crate::server::hermetic_workspace(
            primary.path(),
            &format!(
                "[projects]\nsample = '{}'\n[server]\ntimeouts.index = \"1s\"\nvalidation_interval = \"1h\"\n",
                registered.path().display()
            ),
        )?;
        let preparing = crate::server::RiftMcp::build_settled_unwatched(
            primary.path(),
            rift_index::WorkspaceIndexLimits::default(),
        )
        .await?;
        let root_control = preparing.clone();
        crate::server::hermetic_workspace(registered.path(), "")?;
        std::fs::write(
            registered.path().join("index.ts"),
            "export function known() { return 1; }\n",
        )?;
        let server = crate::server::RiftMcp::build_settled(
            registered.path(),
            rift_index::WorkspaceIndexLimits::default(),
        )
        .await?;
        // Both projects answer a graph search only once their initial publication's
        // lexical commit lands; until then they answer that the index is preparing.
        root_control.lexical_committed().await?;
        server.lexical_committed().await?;
        let settings = rift_server::load_configuration(primary.path())?;
        let proxy = configured_proxy(primary.path(), &settings.projects, &settings.server)?;
        let (root_half, root_client) = tokio::io::duplex(64 * 1024);
        let (root_serving, root_running) = tokio::join!(
            Box::pin(preparing.serve(root_half)),
            Box::pin(().serve(root_client))
        );
        let root_serving = root_serving?;
        proxy.upstream.lock().await.connected = Some(Upstream {
            running: root_running?,
            generation: 0,
        });
        let (project_half, project_client) = tokio::io::duplex(64 * 1024);
        let (project_serving, project_running) = tokio::join!(
            Box::pin(server.serve(project_half)),
            Box::pin(().serve(project_client))
        );
        let project_serving = project_serving?;
        proxy
            .backends
            .get("sample")
            .ok_or("registered backend")?
            .upstream
            .lock()
            .await
            .connected = Some(Upstream {
            running: project_running?,
            generation: 0,
        });
        let request =
            CallToolRequestParams::new("symbols").with_arguments(serde_json::from_value(json!({
                "symbol": "rift://symbol/typescript/index#known",
                "source": "rift://source?namespace=local&project=sample&worktree=local&path=index.ts"
            }))?);
        let mut previous = None;
        for again in [false, true] {
            if again {
                root_control.publish_preparing_fixture().await?;
            }
            let CallToolResponse::Complete(answer) =
                proxy.routed_read(&request).await?.ok_or("routed read")??
            else {
                return Err("complete symbol answer".into());
            };
            assert_ne!(answer.is_error, Some(true), "{answer:?}");
            let value = answer.structured_content.ok_or("structured symbols")?;
            assert_eq!(value["symbols"][0]["name"], "known", "{value}");
            if let Some(previous) = &previous {
                assert_eq!(&value, previous);
            }
            let source = value["symbols"][0]["sources"][0]["source"]
                .as_str()
                .ok_or("known source")?
                .to_owned();
            previous = Some(value);
            Box::pin(assert_project_reads(&proxy, &source)).await?;
            // Control: the root itself is preparing, so its own read fails once its
            // readiness timeout ends.
            let value = root_search(&proxy).await?;
            if again {
                assert_eq!(
                    value["identity"], "rift.server.read_unavailable",
                    "the root waits for its preparation while the registered project answers"
                );
            } else {
                assert_ne!(value["outcome"], "unavailable", "{value}");
            }
        }
        assert_registered_symbol_roots(&proxy, registered.path(), previous.as_ref()).await?;
        root_serving.cancel().await?;
        project_serving.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one connected pair of projects answers every selector"
    )]
    async fn sources_read_each_address_from_the_project_its_selectors_name() -> TestResult {
        use rmcp::ServiceExt as _;
        let primary = tempfile::tempdir()?;
        crate::server::hermetic_workspace(primary.path(), "")?;
        std::fs::write(primary.path().join("main.ts"), "export const root = 1;\n")?;
        let root_server = crate::server::RiftMcp::build_settled(
            primary.path(),
            rift_index::WorkspaceIndexLimits::default(),
        )
        .await?;
        let registered = tempfile::tempdir()?;
        crate::server::hermetic_workspace(registered.path(), "")?;
        std::fs::write(
            registered.path().join("index.ts"),
            "export function known() { return 1; }\nexport const two = 2;\n",
        )?;
        let project_server = crate::server::RiftMcp::build_settled(
            registered.path(),
            rift_index::WorkspaceIndexLimits::default(),
        )
        .await?;
        let proxy = named_proxy(primary.path(), registered.path())?;
        let (root_half, root_client) = tokio::io::duplex(64 * 1024);
        let (root_serving, root_running) = tokio::join!(
            Box::pin(root_server.serve(root_half)),
            Box::pin(().serve(root_client))
        );
        let root_serving = root_serving?;
        proxy.upstream.lock().await.connected = Some(Upstream {
            running: root_running?,
            generation: 0,
        });
        let (project_half, project_client) = tokio::io::duplex(64 * 1024);
        let (project_serving, project_running) = tokio::join!(
            Box::pin(project_server.serve(project_half)),
            Box::pin(().serve(project_client))
        );
        let project_serving = project_serving?;
        proxy
            .backends
            .get("sample")
            .ok_or("registered backend")?
            .upstream
            .lock()
            .await
            .connected = Some(Upstream {
            running: project_running?,
            generation: 0,
        });
        let request =
            CallToolRequestParams::new("sources").with_arguments(serde_json::from_value(json!({
                "source": [
                    "rift://source?namespace=local&path=main.ts",
                    "rift://source?namespace=local&project=sample&path=index.ts#0-37",
                    "rift://source?namespace=local&project=sample&worktree=local&path=index.ts",
                ]
            }))?);
        let CallToolResponse::Complete(answer) =
            proxy.routed_read(&request).await?.ok_or("routed read")??
        else {
            return Err("complete sources answer".into());
        };
        assert_ne!(answer.is_error, Some(true), "{answer:?}");
        let value = answer.structured_content.ok_or("structured sources")?;
        let sources = value["sources"].as_array().ok_or("sources")?;
        assert_eq!(sources.len(), 3, "{value}");
        assert_eq!(sources[0]["text"], "export const root = 1;");
        assert_eq!(
            sources[0]["source"],
            "rift://source?namespace=local&path=main.ts"
        );
        assert_eq!(sources[1]["text"], "export function known() { return 1; }");
        assert_eq!(
            sources[1]["source"],
            "rift://source?namespace=local&project=sample&path=index.ts#0-37"
        );
        assert_eq!(sources[2]["last_line"], 2);
        assert_eq!(
            sources[2]["source"],
            "rift://source?namespace=local&project=sample&path=index.ts"
        );
        let folder = |index: usize| sources[index]["context"]["worktree"].clone();
        assert_ne!(folder(0), folder(1), "{value}");
        assert_eq!(folder(1), folder(2), "{value}");
        let project = sources[1]["context"]["value"].as_str().ok_or("context")?;
        assert!(project.contains("project=sample"), "{value}");
        // The first file has no page 2, and one address of the other project is wrong.
        let second =
            CallToolRequestParams::new("sources").with_arguments(serde_json::from_value(json!({
                "source": [
                    "rift://source?namespace=local&path=main.ts",
                    "rift://source?namespace=local&project=sample&path=index.ts",
                    "rift://source?namespace=local&project=sample&path=gone.ts",
                    "rift://source?namespace=local&project=unknown&path=index.ts",
                ],
                "page": 2,
                "max_results": 1,
            }))?);
        let CallToolResponse::Complete(second) =
            proxy.routed_read(&second).await?.ok_or("routed read")??
        else {
            return Err("complete sources answer".into());
        };
        assert_ne!(second.is_error, Some(true), "{second:?}");
        let second = second.structured_content.ok_or("structured sources")?;
        let sources = second["sources"].as_array().ok_or("sources")?;
        assert_eq!(sources.len(), 4, "{second}");
        assert_eq!(sources[0]["page"], 2, "{second}");
        assert_eq!(sources[0]["pages"], 1, "{second}");
        assert_eq!(sources[0]["text"], "", "{second}");
        assert!(sources[0].get("first_line").is_none(), "{second}");
        assert_eq!(sources[1]["text"], "export const two = 2;", "{second}");
        assert_eq!(sources[2]["code"], "resource_not_found", "{second}");
        assert_eq!(
            sources[2]["source"],
            "rift://source?namespace=local&project=sample&path=gone.ts"
        );
        assert_eq!(
            sources[3]["source"],
            "rift://source?namespace=local&project=unknown&path=index.ts"
        );
        assert!(sources[3]["message"].is_string(), "{second}");
        let explicit =
            CallToolRequestParams::new("sources").with_arguments(serde_json::from_value(json!({
                "source": "rift://source?namespace=local&project=local&worktree=local&path=main.ts"
            }))?);
        let CallToolResponse::Complete(explicit) =
            proxy.routed_read(&explicit).await?.ok_or("routed read")??
        else {
            return Err("complete sources answer".into());
        };
        assert_eq!(
            explicit.structured_content.ok_or("structured sources")?["sources"][0]["source"],
            "rift://source?namespace=local&path=main.ts"
        );
        root_serving.cancel().await?;
        project_serving.cancel().await?;
        Ok(())
    }

    async fn assert_registered_symbol_roots(
        proxy: &RiftProxy,
        registered: &std::path::Path,
        expected: Option<&serde_json::Value>,
    ) -> TestResult {
        for project in [None, Some("sample")] {
            let mut selected = rift_protocol::identity::SourceAddress::builder(
                rift_protocol::identity::SourceNamespace::Local,
                rift_protocol::identity::SourceTarget::Path("index.ts".into()),
            )
            .selector(
                "worktree",
                registered
                    .canonicalize()?
                    .to_str()
                    .ok_or("registered root text")?,
            );
            if let Some(project) = project {
                selected = selected.selector("project", project);
            }
            let rooted = CallToolRequestParams::new("symbols").with_arguments(
                serde_json::from_value(json!({"symbol":"rift://symbol/typescript/index#known", "source":selected.build()?}))?
            );
            let CallToolResponse::Complete(answer) = proxy
                .routed_read(&rooted)
                .await?
                .ok_or("root-selected read")??
            else {
                return Err("complete root-selected symbol answer".into());
            };
            assert_ne!(answer.is_error, Some(true), "{answer:?}");
            assert_eq!(answer.structured_content.as_ref(), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_registered_project_scope_names_its_refused_file_as_the_registration_writes_it()
    -> TestResult {
        use rmcp::ServiceExt as _;
        let primary = tempfile::tempdir()?;
        let app = primary.path().join("app");
        std::fs::create_dir_all(app.join(".git"))?;
        std::fs::write(
            app.join("index.ts"),
            "export function known() { return 1; }\n",
        )?;
        std::fs::write(app.join("rift.toml"), "[search]\npool_slots = false\n")?;
        let mut saved = rift_protocol::configuration::ProjectsConfiguration::default();
        saved.insert("app".to_owned(), "app".to_owned());
        let registrations =
            super::projects::Registrations::accept(primary.path(), &saved, &[], None)?;
        let proxy = RiftProxy::with_configuration(
            primary.path(),
            test_identity(),
            OutputPolicy::All,
            &rift_protocol::configuration::ServerConfiguration::default(),
            registrations,
        );
        let server = crate::server::RiftMcp::build_settled(
            &app,
            rift_index::WorkspaceIndexLimits::default(),
        )
        .await?;
        let (project_half, project_client) = tokio::io::duplex(64 * 1024);
        let (project_serving, project_running) = tokio::join!(
            Box::pin(server.serve(project_half)),
            Box::pin(().serve(project_client))
        );
        let project_serving = project_serving?;
        proxy
            .backends
            .get("app")
            .ok_or("registered backend")?
            .upstream
            .lock()
            .await
            .connected = Some(Upstream {
            running: project_running?,
            generation: 0,
        });
        let request =
            CallToolRequestParams::new("symbols").with_arguments(serde_json::from_value(json!({
                "symbol": "rift://symbol/typescript/index#known",
                "source": "rift://source?namespace=local&project=app&worktree=local&path=index.ts"
            }))?);
        // The file as connected, then edited to refuse another key after the client connected.
        for (document, location) in [
            ("[search]\npool_slots = false\n", "app/rift.toml:2:14"),
            (
                "[search]\n\n[server]\nunknown_key = 1\n",
                "app/rift.toml:4:1",
            ),
        ] {
            std::fs::write(app.join("rift.toml"), document)?;
            let CallToolResponse::Complete(answer) =
                proxy.routed_read(&request).await?.ok_or("routed read")??
            else {
                return Err("complete project answer".into());
            };
            assert_eq!(answer.is_error, Some(true), "{answer:?}");
            let text = answer
                .content
                .iter()
                .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
                .collect::<String>();
            assert!(text.contains(&format!("location {location}")), "{text}");
            let error = &answer.meta.as_ref().ok_or("error metadata")?.0["rift/error"];
            let message = error["message"].as_str().ok_or("error message")?;
            assert!(
                message.contains(&format!("location {location}")),
                "{message}"
            );
        }
        project_serving.cancel().await?;
        Ok(())
    }

    /// Asserts the registered project's edges, search and flows answer for `known`, whose
    /// source is `known_source`, through `proxy`.
    async fn assert_project_reads(proxy: &RiftProxy, known_source: &str) -> TestResult {
        for (tool, arguments) in [
            (
                "edges",
                json!({
                    "symbol": "rift://symbol/typescript/index#known",
                    "source": "rift://source?namespace=local&project=sample&worktree=local&path=index.ts"
                }),
            ),
            (
                "search",
                json!({"query": "SELECT ?symbol { SERVICE :search { ?hit :query 'known'; :scope 'local@sample'; :symbol ?symbol } }"}),
            ),
            // The source endpoint names the project; the symbol endpoint reads there too.
            (
                "flows",
                json!({
                    "from": "rift://symbol/typescript/index#known",
                    "to": known_source
                }),
            ),
        ] {
            let request =
                CallToolRequestParams::new(tool).with_arguments(serde_json::from_value(arguments)?);
            let CallToolResponse::Complete(answer) =
                proxy.routed_read(&request).await?.ok_or("routed read")??
            else {
                return Err("complete project answer".into());
            };
            assert_ne!(answer.is_error, Some(true), "{answer:?}");
            let value = answer
                .structured_content
                .ok_or("structured project answer")?;
            if tool == "flows" {
                assert_eq!(
                    value["to"]
                        .as_str()
                        .map(|source| source.contains("project=sample")),
                    Some(true),
                    "the answer echoes the requested endpoint: {value}"
                );
            } else if tool == "edges" {
                let places = ["in", "out"]
                    .into_iter()
                    .flat_map(|direction| {
                        value["symbols"][0]["edges"][direction]["items"]
                            .as_array()
                            .into_iter()
                            .flatten()
                    })
                    .flat_map(|edge| edge["at"].as_array().into_iter().flatten())
                    .collect::<Vec<_>>();
                assert!(!places.is_empty(), "{value}");
                assert!(
                    places.iter().all(|place| place["source"]
                        .as_str()
                        .is_some_and(|source| source.contains("project=sample"))),
                    "{value}"
                );
            } else {
                assert_eq!(
                    value["answer"]["bindings"].as_array().map(Vec::len),
                    Some(1),
                    "{value}"
                );
                assert_eq!(
                    value["answer"]["bindings"][0]["symbol"]["value"],
                    "rift://symbol/typescript/index#known",
                    "{value}"
                );
            }
        }
        Ok(())
    }

    /// The structured answer the proxy's root gives a local search for `known`.
    /// The root's structured answer, or the `rift/error` metadata of its failure.
    async fn root_search(proxy: &RiftProxy) -> TestResult<serde_json::Value> {
        let request = CallToolRequestParams::new("search").with_arguments(
            serde_json::from_value(json!({
                "query": "SELECT ?symbol { SERVICE :search { ?hit :query 'known'; :scope 'local'; :symbol ?symbol } }"
            }))?,
        );
        let CallToolResponse::Complete(answer) =
            proxy.routed_read(&request).await?.ok_or("routed read")??
        else {
            return Err("complete root answer".into());
        };
        let failure = answer.meta.and_then(|mut meta| meta.0.remove("rift/error"));
        Ok(answer
            .structured_content
            .or(failure)
            .ok_or("structured root answer")?)
    }

    fn profile_proxy(root: &std::path::Path) -> TestResult<RiftProxy> {
        std::fs::create_dir(root.join("docs"))?;
        let configuration: rift_protocol::configuration::WorkspaceConfiguration =
            serde_json::from_value(json!({"profiles":{"docs":{"root":"docs"}}}))?;
        let registrations =
            super::projects::Registrations::accept(root, &configuration.projects, &[], None)?
                .with_profiles(root, &configuration)?;
        Ok(RiftProxy::with_configuration(
            root,
            test_identity(),
            OutputPolicy::All,
            &configuration.server,
            registrations,
        ))
    }

    async fn connect_selected_upstream(
        proxy: &RiftProxy,
        key: &str,
    ) -> TestResult<RunningService<RoleServer, StructuredUpstream>> {
        use rmcp::ServiceExt as _;
        let backend = proxy.backends.get(key).ok_or("accepted backend")?;
        let (client_half, server_half) = tokio::io::duplex(64 * 1024);
        let (running, upstream) = tokio::join!(
            Box::pin(().serve(client_half)),
            Box::pin(
                StructuredUpstream {
                    root: backend.root.to_string_lossy().into_owned()
                }
                .serve(server_half)
            )
        );
        let mut slot = backend.upstream.lock().await;
        slot.connected = Some(Upstream {
            running: running?,
            generation: 0,
        });
        slot.generation_next = 1;
        Ok(upstream?)
    }

    #[tokio::test]
    async fn unregistered_pattern_scope_refuses_before_forwarding() -> TestResult {
        let primary = tempfile::tempdir()?;
        let proxy = profile_proxy(primary.path())?;
        let invalid = selected_pattern("beacon", "local:unknown")?;
        let error = proxy
            .routed_read(&invalid)
            .await
            .expect_err("unregistered scope");
        assert_eq!(error.slug(), errors::mcp::parameter_invalid::SLUG);
        assert_eq!(
            proxy.backends[":docs"]
                .upstream
                .lock()
                .await
                .generation_next,
            0
        );
        assert_eq!(proxy.upstream.lock().await.generation_next, 0);
        Ok(())
    }

    fn selected_pattern(pattern: &str, scope: &str) -> TestResult<CallToolRequestParams> {
        let statement = format!(
            "SELECT ?symbol ?source {{ SERVICE :search {{ ?hit :pattern '{pattern}'; :scope '{scope}'; :target 'symbol'; :symbol ?symbol; :source ?source }} }}"
        );
        Ok(CallToolRequestParams::new("search")
            .with_arguments(serde_json::from_value(json!({"query":statement}))?))
    }

    fn assert_selected_pattern(answer: CallToolResult, identity: &str) -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryToolPage, RdfTerm};
        let result: QueryToolPage =
            serde_json::from_value(answer.structured_content.ok_or("typed query result")?)?;
        let QueryAnswer::Bindings { bindings, .. } = result.answer else {
            return Err("expected bindings".into());
        };
        let [row] = bindings.as_slice() else {
            return Err(format!("expected one binding: {bindings:?}").into());
        };
        assert_eq!(
            row.get("symbol"),
            Some(&RdfTerm::Iri {
                value: identity.to_owned()
            })
        );
        assert!(
            matches!(row.get("source"), Some(RdfTerm::Literal { value, .. }) if value == "fn beacon() {}")
        );
        Ok(())
    }

    #[tokio::test]
    async fn project_pattern_search_retains_identity_and_source() -> TestResult {
        let primary = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        let proxy = named_proxy(primary.path(), registered.path())?;
        let upstream = connect_selected_upstream(&proxy, "sample").await?;
        let request = selected_pattern("beacon", "local@sample")?;
        let CallToolResponse::Complete(answer) = proxy
            .routed_read(&request)
            .await?
            .ok_or("selected search")??
        else {
            return Err("complete selected search".into());
        };
        assert_selected_pattern(answer, "rift://symbol/rust/app#beacon")?;
        assert_eq!(proxy.upstream.lock().await.generation_next, 0);
        upstream.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_project_profile_query_preserves_its_unavailable_outcome() -> TestResult {
        let primary = tempfile::tempdir()?;
        let proxy = profile_proxy(primary.path())?;
        let upstream = connect_selected_upstream(&proxy, ":docs").await?;
        let request = selected_pattern("refused", "local:docs")?;
        let CallToolResponse::Complete(answer) = proxy
            .routed_read(&request)
            .await?
            .ok_or("selected search")??
        else {
            return Err("complete selected search".into());
        };
        assert_eq!(
            answer.structured_content,
            Some(json!({"outcome": "unavailable", "reason": "no_results_found"})),
        );
        assert_eq!(
            answer.content[0].as_text().ok_or("text answer")?.text,
            "unavailable | no_results_found\n",
        );

        upstream.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_peer_readiness_failure_is_forwarded_unchanged() -> TestResult {
        let primary = tempfile::tempdir()?;
        let proxy = profile_proxy(primary.path())?;
        let upstream = connect_selected_upstream(&proxy, ":docs").await?;
        let request = selected_pattern("waiting", "local:docs")?;
        let CallToolResponse::Complete(answer) = proxy
            .routed_read(&request)
            .await?
            .ok_or("selected search")??
        else {
            return Err("complete selected search".into());
        };
        let CallToolResponse::Complete(expected) = errors::server::read_unavailable()
            .operation("current workspace read")
            .detail("indexing: publishing file rows")
            .mcp()
            .tool_failure(wire::ErrorPhase::Read)
            .into_call_tool_result()?
        else {
            return Err("a registered readiness failure completes the call".into());
        };
        assert_eq!(answer.structured_content, expected.structured_content);
        assert_eq!(answer.is_error, Some(true));
        upstream.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn project_pattern_search_refuses_successful_text_without_structured_result() -> TestResult
    {
        let primary = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        let proxy = named_proxy(primary.path(), registered.path())?;
        let upstream = connect_selected_upstream(&proxy, "sample").await?;
        let request = selected_pattern("plain", "local@sample")?;
        let error = proxy
            .routed_read(&request)
            .await
            .expect_err("successful search requires structured content");
        assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
        assert!(
            error
                .context()
                .any(|(_, value)| value.contains("no structured query result"))
        );
        assert_eq!(proxy.upstream.lock().await.generation_next, 0);
        upstream.cancel().await?;
        Ok(())
    }

    /// A primary proxy with one registered project `sample` whose own `rift.toml` defines `docs`.
    fn project_profile_proxy(
        root: &std::path::Path,
        registered_root: &std::path::Path,
    ) -> TestResult<RiftProxy> {
        std::fs::create_dir_all(registered_root.join(".git"))?;
        std::fs::create_dir_all(registered_root.join("docs"))?;
        std::fs::write(
            registered_root.join("rift.toml"),
            "[profiles.docs]\nroot = 'docs'\n",
        )?;
        let mut configuration = rift_protocol::configuration::WorkspaceConfiguration::default();
        configuration.projects.insert(
            "sample".to_owned(),
            registered_root.to_string_lossy().into_owned(),
        );
        let registrations =
            super::projects::Registrations::accept(root, &configuration.projects, &[], None)?
                .with_profiles(root, &configuration)?;
        Ok(RiftProxy::with_configuration(
            root,
            test_identity(),
            OutputPolicy::All,
            &configuration.server,
            registrations,
        ))
    }

    /// A package symbol goes to the primary server, which reads it from the global API: the
    /// proxy forwards the request as written, with its identity untouched.
    #[tokio::test]
    async fn a_package_symbol_reaches_the_primary_server_unchanged() -> TestResult {
        let primary = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        let proxy = project_profile_proxy(primary.path(), registered.path())?;
        let request = CallToolRequestParams::new("symbols").with_arguments(serde_json::from_value(
            json!({"symbol": "rift://symbol/rust/demo#beacon", "context": "package=pkg:cargo/demo@1.0.0", "page": 1, "max_results": 10}),
        )?);
        assert!(std::ptr::eq(
            proxy.call_backend(&request)?,
            &raw const proxy
        ));
        let upstream = super::candidates::dispatch_symbols_request(&request)?;
        let arguments = upstream.arguments.ok_or("dispatched arguments")?;
        assert_eq!(
            arguments.get("symbol"),
            Some(&json!("rift://symbol/rust/demo#beacon"))
        );
        let context = arguments
            .get("context")
            .and_then(serde_json::Value::as_str)
            .ok_or("dispatched context")?;
        assert_eq!(
            rift_protocol::context::ReadContext::parse(context)?,
            rift_protocol::context::ReadContext::parse("package=pkg:cargo/demo@1.0.0")?
        );
        Ok(())
    }

    /// A profile context reads at that profile's backend, also beside a package: the backend
    /// reads the release with the profile's own configuration, so the proxy forwards the
    /// package and drops the profile it has already routed.
    #[tokio::test]
    async fn a_symbol_context_selects_its_profile_backend_and_preserves_its_address() -> TestResult
    {
        let primary = tempfile::tempdir()?;
        let proxy = profile_proxy(primary.path())?;
        let docs = primary.path().join("docs").canonicalize()?;
        let id = "rift://symbol/rust/app#beacon";
        for context in [
            "profile=docs",
            "package=pkg:cargo/serde@1.0.228&profile=docs",
        ] {
            for tool in ["symbols", "edges"] {
                let request =
                    CallToolRequestParams::new(tool).with_arguments(serde_json::from_value(
                        json!({"symbol": id, "context": context, "page": 2, "max_results": 10}),
                    )?);
                let params: rift_protocol::mcp_edges::EdgesParams =
                    serde_json::from_value(json!({"symbol": id, "context": context}))?;
                let route = super::candidates::candidate_route(params.context.as_ref())?;
                let backend = proxy.candidate_backend(&request, &route, None)?;
                assert_eq!(backend.root.as_ref(), docs.as_path(), "{tool} {context}");
                if tool == "symbols" {
                    assert!(std::ptr::eq(proxy.call_backend(&request)?, backend));
                }
            }
        }
        let request = CallToolRequestParams::new("symbols").with_arguments(serde_json::from_value(
            json!({"symbol": id, "context": "package=pkg:cargo/serde@1.0.228&profile=docs", "page": 2, "max_results": 10}),
        )?);
        let upstream = super::candidates::dispatch_symbols_request(&request)?;
        let arguments = upstream.arguments.ok_or("dispatched arguments")?;
        assert_eq!(arguments.get("symbol"), Some(&json!(id)));
        assert_eq!(arguments.get("page"), Some(&json!(2)));
        assert_eq!(arguments.get("max_results"), Some(&json!(10)));
        let context = arguments
            .get("context")
            .and_then(serde_json::Value::as_str)
            .ok_or("dispatched context")?;
        assert_eq!(
            rift_protocol::context::ReadContext::parse(context)?,
            rift_protocol::context::ReadContext::parse("package=pkg:cargo/serde@1.0.228")?
        );
        let primary_request = CallToolRequestParams::new("symbols")
            .with_arguments(serde_json::from_value(json!({"symbol": id}))?);
        assert!(std::ptr::eq(
            proxy.call_backend(&primary_request)?,
            &raw const proxy
        ));
        assert_eq!(
            super::candidates::dispatch_symbols_request(&primary_request)?.name,
            "symbols"
        );
        let malformed = CallToolRequestParams::new("symbols").with_arguments(
            serde_json::from_value(json!({"symbol": id, "position": "zero"}))?,
        );
        let error = super::candidates::dispatch_symbols_request(&malformed)
            .expect_err("arguments outside the symbols form refuse");
        assert_eq!(error.slug(), errors::mcp::parameter_invalid::SLUG);
        Ok(())
    }

    /// A backend that answers `symbols`, `edges` and `flows` with nothing found and the
    /// context its server names for a call that names none: the live files of the main
    /// worktree, with no profile, since it serves the profile as its own files.
    #[derive(Clone)]
    struct ContextUpstream {
        worktree: String,
    }

    impl rmcp::ServerHandler for ContextUpstream {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            rmcp::model::ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> {
            let arguments = serde_json::Value::Object(request.arguments.unwrap_or_default());
            let context = json!({"value": "worktree=.", "worktree": self.worktree});
            let answer = match request.name.as_ref() {
                "symbols" => json!({
                    "context": context,
                    "symbols": [{
                        "symbol": arguments["symbol"],
                        "sources": [],
                        "closest": []
                    }]
                }),
                "edges" => json!({
                    "context": context,
                    "symbols": [{
                        "symbol": arguments["symbol"],
                        "edges": {"in": {"total": 0, "items": []}, "out": {"total": 0, "items": []}},
                        "closest": [],
                        "page": 1,
                        "pages": 1
                    }]
                }),
                "flows" => json!({
                    "context": context,
                    "from": arguments["from"],
                    "to": arguments["to"],
                    "flows": [],
                    "total": 0,
                    "page": 1,
                    "pages": 0
                }),
                other => {
                    return std::future::ready(Err(ErrorData::invalid_params(
                        format!("unknown tool {other}"),
                        None,
                    )));
                }
            };
            std::future::ready(Ok(CallToolResult::structured(answer).into()))
        }
    }

    /// A profile read prints a context line that names the profile, whether the context or
    /// a source or flow endpoint selected it: the backend serves the profile as its own files
    /// and names none, and the proxy names the profile of the backend it read. The printed
    /// value passed back as `context` reads the same profile.
    #[tokio::test]
    async fn a_profile_answer_prints_a_context_that_reads_the_same_profile() -> TestResult {
        use rmcp::ServiceExt as _;

        let primary = tempfile::tempdir()?;
        let proxy = profile_proxy(primary.path())?;
        let docs = primary.path().join("docs").canonicalize()?;
        let backend = proxy.backends.get(":docs").ok_or("docs backend")?;
        let (client_half, server_half) = tokio::io::duplex(64 * 1024);
        let (running, upstream) = tokio::join!(
            Box::pin(().serve(client_half)),
            Box::pin(
                ContextUpstream {
                    worktree: primary.path().display().to_string()
                }
                .serve(server_half)
            )
        );
        {
            let mut slot = backend.upstream.lock().await;
            slot.connected = Some(Upstream {
                running: running?,
                generation: 0,
            });
            slot.generation_next = 1;
        }
        let upstream = upstream?;
        let id = "rift://symbol/rust/app#beacon";
        let source = "rift://source?namespace=local&profile=docs&path=lib.rs";
        let ranged = "rift://source?namespace=local&profile=docs&path=lib.rs#0-14";
        let calls = [
            ("symbols", json!({"symbol": id, "source": source})),
            ("edges", json!({"symbol": id, "source": source})),
            ("flows", json!({"from": ranged, "to": id})),
            ("symbols", json!({"symbol": id, "context": "profile=docs"})),
            ("edges", json!({"symbol": id, "context": "profile=docs"})),
            (
                "flows",
                json!({"from": id, "to": id, "context": "profile=docs"}),
            ),
        ];
        for (tool, arguments) in calls {
            let request =
                CallToolRequestParams::new(tool).with_arguments(serde_json::from_value(arguments)?);
            let CallToolResponse::Complete(answer) = proxy
                .routed_read(&request)
                .await?
                .ok_or("a routed read")??
            else {
                return Err("a complete answer".into());
            };
            let structured = answer.structured_content.ok_or("typed answer")?;
            assert_eq!(
                structured["context"]["value"], "worktree=.&profile=docs",
                "{tool} {structured}"
            );
            let text = &answer.content[0].as_text().ok_or("text answer")?.text;
            assert!(
                text.contains("context: worktree=.&profile=docs (main worktree)\n"),
                "{tool} {text}"
            );
            let replayed = rift_protocol::context::ReadContext::parse(
                structured["context"]["value"]
                    .as_str()
                    .ok_or("context value")?,
            )?;
            let replay = CallToolRequestParams::new(tool).with_arguments(serde_json::from_value(
                json!({"symbol": id, "context": replayed.to_string()}),
            )?);
            let route = super::candidates::candidate_route(Some(&replayed))?;
            let selected = proxy.candidate_backend(&replay, &route, None)?;
            assert_eq!(selected.root.as_ref(), docs.as_path(), "{tool} {replayed}");
        }
        assert_eq!(proxy.upstream.lock().await.generation_next, 0);
        upstream.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn project_profile_scope_and_identity_select_the_profile_backend() -> TestResult {
        let primary = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        let proxy = project_profile_proxy(primary.path(), registered.path())?;
        let scoped = CallToolRequestParams::new("search").with_arguments(serde_json::from_value(
            json!({"scope": "local@sample:docs"}),
        )?);
        let backend = proxy.call_backend(&scoped)?;
        assert_eq!(
            backend.root.as_ref(),
            registered.path().join("docs").canonicalize()?.as_path()
        );
        assert_eq!(
            backend.owner,
            rift_protocol::identity::SymbolNamespace::Local
        );
        let primary_scope = CallToolRequestParams::new("search")
            .with_arguments(serde_json::from_value(json!({"scope": "local@sample"}))?);
        assert_eq!(
            proxy.call_backend(&primary_scope)?.root.as_ref(),
            registered.path().canonicalize()?.as_path()
        );
        let owner: rift_protocol::identity::SymbolNamespace =
            rift_protocol::identity::SymbolNamespace::NamedProfileLocal {
                project: "sample".to_owned(),
                name: "docs".to_owned(),
            };
        let id = rift_protocol::identity::SymbolAddress::new(
            &rift_protocol::read::Language::from_identity_segment("rust")
                .expect("fixture language"),
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["app".into()],
                vec!["beacon".into()],
            ),
        )?
        .as_str()
        .to_owned();
        let by_source =
            CallToolRequestParams::new("symbols").with_arguments(serde_json::from_value(json!({
                "symbol": id,
                "source": "rift://source?namespace=local&project=sample&profile=docs&path=lib.rs"
            }))?);
        assert!(std::ptr::eq(proxy.call_backend(&by_source)?, backend));
        for arguments in [
            json!({"scope":"local@sample:api"}),
            json!({"scope":"local@sample", "fqdn":id, "context":owner}),
            json!({"scope":"global", "fqdn":id, "context":owner}),
        ] {
            let request = CallToolRequestParams::new("search")
                .with_arguments(serde_json::from_value(arguments)?);
            let error = proxy
                .call_backend(&request)
                .expect_err("unaccepted or conflicting owner refuses before connection");
            assert_eq!(error.slug(), errors::mcp::parameter_invalid::SLUG);
        }
        let all: rift_protocol::read::SearchParams =
            serde_json::from_value(json!({"query":"beacon", "scope":"all"}))?;
        let selected = proxy
            .candidate_backends(&all)?
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>();
        assert_eq!(selected, ["local", "sample", "sample:docs"]);
        for backend in proxy.backends.values() {
            assert_eq!(backend.upstream.lock().await.generation_next, 0);
        }
        assert!(!registered.path().join(".rift").exists());
        Ok(())
    }

    #[tokio::test]
    async fn project_profile_pattern_search_qualifies_identities_with_the_profile_owner()
    -> TestResult {
        let primary = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        let proxy = project_profile_proxy(primary.path(), registered.path())?;
        let upstream = connect_selected_upstream(&proxy, "sample:docs").await?;
        let request = selected_pattern("beacon", "local@sample:docs")?;
        let CallToolResponse::Complete(answer) = proxy
            .routed_read(&request)
            .await?
            .ok_or("selected search")??
        else {
            return Err("complete selected search".into());
        };
        assert_selected_pattern(answer, "rift://symbol/rust/app#beacon")?;
        assert_eq!(proxy.upstream.lock().await.generation_next, 0);
        assert_eq!(
            proxy.backends["sample"]
                .upstream
                .lock()
                .await
                .generation_next,
            0
        );
        upstream.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn named_and_profile_search_views_refuse_removed_backend_without_forwarding() -> TestResult
    {
        for (scope, key) in [("local@sample", "sample"), ("local:docs", ":docs")] {
            let primary = tempfile::tempdir()?;
            let registered = tempfile::tempdir()?;
            let mut proxy = if key == "sample" {
                named_proxy(primary.path(), registered.path())?
            } else {
                profile_proxy(primary.path())?
            };
            let upstream = connect_selected_upstream(&proxy, key).await?;
            let mut params: rift_protocol::read::SearchParams =
                serde_json::from_value(json!({"query":"beacon", "scope":scope}))?;
            let (rift_protocol::search_read::SearchReadResult::Results(answer), _) = proxy
                .captured_search(&params)
                .await
                .map_err(|error| format!("{error:?}"))?
            else {
                return Err("complete search".into());
            };
            params.view = Some(answer.view.ok_or("initial view")?.id);
            proxy.backends = Arc::new(std::collections::BTreeMap::new());
            let (result, _) = proxy
                .captured_search(&params)
                .await
                .map_err(|error| format!("{error:?}"))?;
            let rift_protocol::search_read::SearchReadResult::Unavailable(
                rift_protocol::search_read::SearchUnavailable::Unavailable { reason, .. },
            ) = result
            else {
                return Err("removed backend must refuse held view".into());
            };
            assert_eq!(
                reason,
                rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext
            );
            assert_eq!(proxy.upstream.lock().await.generation_next, 0);
            upstream.cancel().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn named_backend_retains_root_owner_and_independent_connection_state() -> TestResult {
        let primary = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        let proxy = named_proxy(primary.path(), registered.path())?;
        let request = CallToolRequestParams::new("search")
            .with_arguments(serde_json::from_value(json!({"scope": "local@sample"}))?);
        let backend = proxy.call_backend(&request)?;
        assert_eq!(
            backend.root.as_ref(),
            registered.path().canonicalize()?.as_path()
        );
        assert_eq!(
            backend.owner,
            rift_protocol::identity::SymbolNamespace::Local
        );
        assert!(!Arc::ptr_eq(&proxy.upstream, &backend.upstream));
        assert!(!Arc::ptr_eq(&proxy.advertised, &backend.advertised));
        assert_eq!(proxy.server.timeouts, backend.server.timeouts);
        assert_eq!(proxy.upstream.lock().await.generation_next, 0);
        assert_eq!(backend.upstream.lock().await.generation_next, 0);
        assert!(!primary.path().join(".rift").exists());
        assert!(!registered.path().join(".rift").exists());
        Ok(())
    }

    fn assert_named_get(
        first_value: &serde_json::Value,
        arguments: &serde_json::Value,
        proxy: &RiftProxy,
    ) {
        let [first_value] = first_value["symbols"]
            .as_array()
            .map(Vec::as_slice)
            .expect("a symbols answer")
        else {
            panic!("one requested id answers one entry: {first_value}");
        };
        assert_eq!(first_value["symbol"], arguments["symbol"]);
        let source = &first_value["sources"][0];
        let uri = rift_protocol::identity::SourceAddress::parse(
            source["source"].as_str().expect("source address"),
        )
        .expect("source address");
        assert_eq!(
            uri.target(),
            &rift_protocol::identity::SourceTarget::Path("lib.rs".into())
        );
        assert!(source.get("signatures").is_none());
        assert_eq!(
            proxy.backends["sample"].owner,
            rift_protocol::identity::SymbolNamespace::Local
        );
    }

    /// The git revision the named initial read selects.
    #[cfg(unix)]
    const HEAD: &str = "HEAD";

    /// The commit the backend answers the named initial read at.
    #[cfg(unix)]
    const COMMIT_REVISION: &str = "1f2080e49da12fee4431e6872630509355cd62d1";

    #[cfg(unix)]
    async fn answer_named_symbol_requests(
        upstream: tokio::io::DuplexStream,
    ) -> std::io::Result<u32> {
        use tokio::io::AsyncWriteExt as _;
        let (reading, mut writing) = tokio::io::split(upstream);
        let mut lines = tokio::io::BufReader::new(reading).lines();
        let mut count = 0;
        while count < 2 {
            let line = lines
                .next_line()
                .await?
                .ok_or(std::io::ErrorKind::UnexpectedEof)?;
            let request: serde_json::Value = serde_json::from_str(&line)?;
            assert_eq!(
                request["params"]["arguments"]["symbol"],
                "rift://symbol/rust/app#load"
            );
            assert_eq!(
                request["params"]["arguments"]["context"],
                format!("worktree=.&revision={HEAD}")
            );
            let answer = json!({"content":[],"structuredContent":{"symbols":[{
                "symbol":"rift://symbol/rust/app#load",
                "name":"load",
                "page":1,
                "pages":1,
                "sources":[{"source":format!("rift://source?namespace=local&project=local&revision={}&path=lib.rs#0-12", COMMIT_REVISION),"path":"lib.rs","line":1,"kind":"function"}]
            }]}});
            let response = json!({"jsonrpc":"2.0","id":request["id"],"result":answer});
            writing
                .write_all(format!("{response}\n").as_bytes())
                .await?;
            count += 1;
        }
        Ok::<_, std::io::Error>(count)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn named_get_keeps_typed_ids_and_the_accepted_root_after_registered_root_retargets()
    -> TestResult {
        use std::os::unix::fs::symlink;
        let primary = tempfile::tempdir()?;
        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let registration_path = primary.path().join("registered");
        symlink(first.path(), &registration_path)?;
        let mut proxy = named_proxy(primary.path(), &registration_path)?;
        let backend = proxy.backends.get("sample").ok_or("accepted backend")?;
        let (running, upstream) = direct_upstream();
        {
            let mut slot = backend.upstream.lock().await;
            slot.connected = Some(Upstream {
                running,
                generation: 0,
            });
            slot.generation_next = 1;
        }
        let answering = tokio::spawn(answer_named_symbol_requests(upstream));
        let arguments = json!({"symbol":"rift://symbol/rust/app#load","source":"rift://source?namespace=local&project=sample&path=lib.rs","context":format!("revision={HEAD}")});
        let request = CallToolRequestParams::new("symbols")
            .with_arguments(serde_json::from_value(arguments.clone())?);
        let first_response = proxy
            .routed_read(&request)
            .await?
            .ok_or("captured request")??;
        let CallToolResponse::Complete(first_response) = first_response else {
            return Err("complete result".into());
        };
        let first_value = first_response.structured_content.ok_or("typed result")?;
        assert_named_get(&first_value, &arguments, &proxy);
        let source = rift_protocol::identity::SourceAddress::parse(
            first_value["symbols"][0]["sources"][0]["source"]
                .as_str()
                .ok_or("source address")?,
        )?;
        assert_eq!(source.selector("revision"), Some(COMMIT_REVISION));
        std::fs::remove_file(&registration_path)?;
        symlink(second.path(), &registration_path)?;
        let repeated = CallToolRequestParams::new("symbols")
            .with_arguments(serde_json::from_value(arguments.clone())?);
        // Keep the same accepted startup root even after the configured symlink changes.
        assert_eq!(
            proxy.backends["sample"].accepted_root.as_deref(),
            Some(first.path().canonicalize()?.as_path())
        );
        let repeated_response = proxy
            .routed_read(&repeated)
            .await?
            .ok_or("repeated request")??;
        let CallToolResponse::Complete(repeated_response) = repeated_response else {
            return Err("complete repeated result".into());
        };
        assert_named_get(
            repeated_response
                .structured_content
                .as_ref()
                .ok_or("repeated value")?,
            &arguments,
            &proxy,
        );
        assert_eq!(answering.await??, 2);
        proxy.backends = Arc::new(std::collections::BTreeMap::new());
        assert!(
            proxy.routed_read(&repeated).await.is_err(),
            "a removed registration answers no read"
        );
        Ok(())
    }

    #[tokio::test]
    async fn unknown_or_conflicting_named_scope_never_leases_a_backend() -> TestResult {
        let primary = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        let proxy = named_proxy(primary.path(), registered.path())?;
        let id = rift_protocol::identity::SymbolAddress::new(
            &rift_protocol::read::Language::from_identity_segment("rust")
                .expect("fixture language"),
            &rift_protocol::identity::SymbolPath::from_module(vec!["beacon".into()]),
        )?
        .as_str()
        .to_owned();
        let owner: rift_protocol::identity::SymbolNamespace =
            rift_protocol::identity::SymbolNamespace::NamedLocal {
                name: "unknown".to_owned(),
            };
        for arguments in [
            json!({"scope":"local@unknown"}),
            json!({"scope":"local@sample", "fqdn":id, "context":owner}),
        ] {
            let request = CallToolRequestParams::new("search")
                .with_arguments(serde_json::from_value(arguments)?);
            let error = proxy
                .call_backend(&request)
                .expect_err("unaccepted owner refuses before connection");
            assert_eq!(error.slug(), errors::mcp::parameter_invalid::SLUG);
        }
        assert_eq!(proxy.backends.len(), 1);
        assert_eq!(proxy.upstream.lock().await.generation_next, 0);
        assert_eq!(
            proxy.backends["sample"]
                .upstream
                .lock()
                .await
                .generation_next,
            0
        );
        assert!(!primary.path().join(".rift").exists());
        assert!(!registered.path().join(".rift").exists());
        Ok(())
    }

    #[tokio::test]
    async fn named_adoption_refuses_wrong_root_or_owner_before_connection() -> TestResult {
        let root = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let owner: rift_protocol::identity::SymbolNamespace =
            rift_protocol::identity::SymbolNamespace::NamedLocal {
                name: "sample".to_owned(),
            };
        for (recorded_root, recorded_owner) in [
            (
                root.path().canonicalize()?,
                rift_protocol::identity::SymbolNamespace::Local,
            ),
            (other.path().canonicalize()?, owner.clone()),
        ] {
            let mut lock = recorded_lock(1);
            lock.root = Some(recorded_root);
            lock.namespace = Some(recorded_owner);
            let refusal = super::adopt_presence_for_owner(
                root.path(),
                &owner,
                crate::election::ServerPresence::Serving(Box::new(lock)),
                &test_identity(),
                &mut Replacement::default(),
            )
            .await
            .expect_err("a foreign lock cannot reach the connect or replacement path");
            assert_eq!(refusal.slug(), errors::mcp::election_storage_failed::SLUG);
        }
        assert!(!root.path().join(".rift").exists());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn forwarding_budget_records_the_registered_error_before_transport_conversion()
    -> TestResult {
        use rmcp::ServiceExt as _;

        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_mcp=debug")
            .install()?;
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("rift.toml"),
            "[server]\ntimeouts.index = \"1s\"\ntimeouts.search = \"1s\"\n",
        )?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::default());
        let (running, _upstream_silent) = direct_upstream();
        {
            let mut slot = proxy.upstream.lock().await;
            slot.connected = Some(Upstream {
                running,
                generation: 0,
            });
            slot.generation_next = 1;
        }
        let (proxy_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let (forwarding, client) =
            tokio::join!(proxy.serve(proxy_transport), ().serve(client_transport));
        let forwarding = forwarding?;
        let client = client?;
        let error = client
            .call_tool(CallToolRequestParams::new("search"))
            .await
            .expect_err("a silent upstream refuses at the forwarding budget");
        let ServiceError::McpError(error) = error else {
            return Err("forwarding budget refusal retains its JSON-RPC error".into());
        };
        let data: wire::ErrorData =
            serde_json::from_value(error.data.ok_or("refusal carries its wire payload")?)?;
        assert_eq!(data.code, wire::ErrorCode::TemporarilyUnavailable);
        assert_eq!(data.retry, wire::RetryDirective::SameRequest);
        let records = drain.queued_records();
        let completed = records
            .iter()
            .find(|record| record.message() == "tool forward completed")
            .ok_or("operation records its completed refusal")?;
        let fields: serde_json::Value = serde_json::from_str(completed.fields())?;
        let operation = &fields["root_span"];
        assert_eq!(operation["name"], "mcp.forward");
        assert_eq!(operation["fields"]["operation"], "tools/call");
        assert_eq!(operation["fields"]["tool"], "search");
        assert!(!operation["fields"]["caller_request_id"].is_null());
        assert!(!operation["fields"]["request_id"].is_null());
        assert_eq!(
            operation["fields"]["error.type"],
            errors::mcp::forward_unanswered::SLUG.as_str()
        );
        assert_eq!(fields["is_error"], "true");
        client.cancel().await?;
        forwarding.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn all_output_keeps_both_contents_of_a_resource_read() -> TestResult {
        let proxied = proxied_client(OutputPolicy::All).await?;
        let result = proxied
            .client
            .read_resource(ReadResourceRequestParams::new(TWO_CONTENT_URI))
            .await?;
        assert_eq!(
            media_types(&result),
            [Some("text/plain"), Some("application/json")]
        );
        Ok(())
    }

    #[test]
    fn text_output_passes_an_input_required_resource_read_through() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::Text);
        let input_required = InputRequiredResult::from_request_state("opaque");
        match proxy.selected_resource(ReadResourceResponse::InputRequired(input_required.clone())) {
            ReadResourceResponse::InputRequired(passed) => {
                assert_eq!(passed.request_state, input_required.request_state);
            }
            other => panic!("an input request must pass through, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn text_output_keeps_is_error_on_a_failing_result() -> TestResult {
        let proxied = proxied_client(OutputPolicy::Text).await?;
        let result = proxied
            .client
            .call_tool(CallToolRequestParams::new("failing"))
            .await?;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.structured_content, None);
        assert_eq!(result.content.len(), 1, "content must stay: {result:?}");
        Ok(())
    }

    #[tokio::test]
    async fn all_output_keeps_schemas_and_structured_content_through_the_handlers() -> TestResult {
        let proxied = proxied_client(OutputPolicy::All).await?;
        let tools = proxied.client.list_all_tools().await?;
        assert_eq!(tools.len(), 2, "every page must be listed");
        assert!(
            tools.iter().all(|tool| tool.output_schema.is_some()),
            "all output must list the output schema on every page: {tools:?}"
        );

        let result = proxied
            .client
            .call_tool(CallToolRequestParams::new("search"))
            .await?;
        let value = result
            .structured_content
            .as_ref()
            .ok_or("structured search result")?;
        let result_view: rift_protocol::query::QueryToolPage =
            serde_json::from_value(value.clone())?;
        assert_eq!(
            result_view.answer,
            rift_protocol::query::QueryAnswer::Bindings {
                variables: vec!["symbol".to_owned()],
                bindings: Vec::new()
            }
        );
        assert_eq!(result.content.len(), 1, "content must stay: {result:?}");
        Ok(())
    }

    #[test]
    fn a_proxy_clone_keeps_the_output_policy() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::Text);
        assert_eq!(proxy.clone().output, OutputPolicy::Text);
    }

    #[test]
    fn text_output_passes_input_required_and_task_answers_through() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::Text);

        let input_required = InputRequiredResult::from_request_state("opaque");
        match proxy.selected_response(CallToolResponse::InputRequired(input_required.clone())) {
            CallToolResponse::InputRequired(passed) => {
                assert_eq!(passed.request_state, input_required.request_state);
            }
            other => panic!("an input request must pass through, got {other:?}"),
        }

        let task = CreateTaskResult::new(Task::new(
            "task-1",
            TaskStatus::Working,
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00Z",
        ));
        match proxy.selected_response(CallToolResponse::Task(task.clone())) {
            CallToolResponse::Task(passed) => assert_eq!(passed, task),
            other => panic!("a task answer must pass through, got {other:?}"),
        }
    }

    /// A start window that closes on a held election with no document logs one record
    /// naming the rounds it ran, the last presence of the workspace election, the time it
    /// took, and the refusal it returns. Repeated probes
    /// with the same failed read log that read once.
    #[tokio::test(start_paused = true)]
    async fn an_exhausted_start_window_records_what_it_last_saw() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = claim(directory.path())?;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let refusal = connect_upstream(directory.path(), &test_identity())
            .await
            .expect_err("a holder that never publishes must exhaust the start window")
            .mcp()
            .tool_error(wire::ErrorPhase::Read);
        drop(recorder);
        let records = drain.queued_records();
        let messages = |message: &str| {
            records
                .iter()
                .filter(|record| record.message() == message)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            messages("election probe read failed").len(),
            1,
            "a failed read repeated every round logs once"
        );
        let closed = messages("start window closed without a server that answers");
        assert_eq!(closed.len(), 1, "the window's close logs once");
        assert_eq!(closed[0].level(), "info");
        let fields: serde_json::Value = serde_json::from_str(closed[0].fields())?;
        let rounds: u32 = fields["rounds"].as_str().ok_or("rounds")?.parse()?;
        assert!(rounds > 1, "{fields}");
        let elapsed_ms: u64 = fields["elapsed_ms"].as_str().ok_or("elapsed_ms")?.parse()?;
        assert!(
            elapsed_ms >= u64::try_from(crate::spawn::START_WAIT_MAX.as_millis())?,
            "{fields}"
        );
        assert_eq!(fields["presence"], "Starting");
        assert_eq!(fields["refusal"], refusal.message.as_ref());
        Ok(())
    }

    /// Accepts each connection to `listener` and closes it at once: a port that answers a
    /// connect and then serves nothing.
    async fn close_each_connection(listener: tokio::net::TcpListener) -> std::io::Result<()> {
        loop {
            drop(listener.accept().await?);
        }
    }

    /// A recorded server whose port answers a connect but serves no MCP is treated as
    /// stale, and the failed connect is recorded.
    #[tokio::test]
    async fn adopt_treats_a_recorded_server_that_serves_nothing_as_stale() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        guard.publish(&recorded_lock(listener.local_addr()?.port()))?;
        let closing = tokio::spawn(close_each_connection(listener));
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        let adopted = adopt_serving(
            directory.path(),
            &test_identity(),
            &mut Replacement::default(),
        )
        .await?;
        drop(recorder);

        assert!(
            adopted.is_none(),
            "a server that serves nothing is not adopted"
        );
        let records = drain.queued_records();
        let stale = records
            .iter()
            .find(|record| {
                record.message() == "recorded server did not answer; treating the lock as stale"
            })
            .ok_or("the failed connect is recorded")?;
        let fields: serde_json::Value = serde_json::from_str(stale.fields())?;
        let failure = fields["failure"]
            .as_str()
            .ok_or("stale connect failure is recorded")?;
        assert!(
            failure.contains("MCP proxy initialization failed"),
            "{failure}"
        );
        assert!(failure.contains("Send message error"), "{failure}");
        closing.abort();
        Ok(())
    }

    #[tokio::test]
    async fn lost_feedback_response_invalidates_the_lease_without_replay() -> TestResult {
        let directory = tempfile::tempdir()?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::All);
        let (running, mut upstream) = direct_upstream();
        {
            let mut slot = proxy.upstream.lock().await;
            slot.connected = Some(Upstream {
                running,
                generation: 0,
            });
            slot.generation_next = 1;
        }
        let observed = tokio::spawn(async move {
            let mut line = String::new();
            tokio::io::BufReader::new(&mut upstream)
                .read_line(&mut line)
                .await?;
            Ok::<_, std::io::Error>(serde_json::from_str::<serde_json::Value>(&line)?)
        });
        let request = CallToolRequestParams::new("feedback").with_arguments(
            serde_json::from_value(json!({"text":"sensitive report fixture"}))?,
        );
        let result = proxy.forward_feedback(request).await;
        let error = result.expect_err("lost response leaves delivery unconfirmed");
        assert_eq!(error.slug(), errors::mcp::feedback_unconfirmed::SLUG);
        assert!(!error.to_string().contains("sensitive report fixture"));
        let observed = observed.await??;
        assert_eq!(observed["params"]["name"], "feedback");
        assert!(proxy.upstream.lock().await.connected.is_none());
        Ok(())
    }

    /// Answers each request read off `upstream` with `answer` of its method, as a
    /// workspace server answering a request with a result of the kind it chose.
    async fn answer_requests(
        upstream: tokio::io::DuplexStream,
        answer: fn(&str) -> serde_json::Value,
    ) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt as _;
        let (reading, mut writing) = tokio::io::split(upstream);
        let mut lines = tokio::io::BufReader::new(reading).lines();
        loop {
            let line = lines
                .next_line()
                .await?
                .ok_or(std::io::ErrorKind::UnexpectedEof)?;
            let request: serde_json::Value = serde_json::from_str(&line)?;
            let result = answer(request["method"].as_str().unwrap_or_default());
            let response = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
            writing
                .write_all(format!("{response}\n").as_bytes())
                .await?;
        }
    }

    /// A downstream client declaring `client` of a proxy whose upstream answers through
    /// [`answer_requests`]. The fields keep the connection tasks alive.
    struct AnsweredClient {
        client: RunningService<RoleClient, rmcp::model::ClientConfig>,
        _answering: tokio::task::JoinHandle<std::io::Result<()>>,
        _connection: tokio::task::JoinHandle<Result<(), rift_error::RiftError>>,
        _directory: tempfile::TempDir,
    }

    async fn answered_client(
        client: rmcp::model::ClientConfig,
        answer: fn(&str) -> serde_json::Value,
    ) -> TestResult<AnsweredClient> {
        use rmcp::ServiceExt as _;
        let directory = tempfile::tempdir()?;
        let proxy = RiftProxy::new(directory.path(), test_identity(), OutputPolicy::All);
        let (running, upstream) = direct_upstream();
        {
            let mut slot = proxy.upstream.lock().await;
            slot.connected = Some(Upstream {
                running,
                generation: 0,
            });
            slot.generation_next = 1;
        }
        let answering = tokio::spawn(answer_requests(upstream, answer));
        let (proxy_half, client_half) = tokio::io::duplex(64 * 1024);
        let connection = tokio::spawn(serve_connection(proxy, proxy_half));
        Ok(AnsweredClient {
            client: Box::pin(client.serve(client_half)).await?,
            _answering: answering,
            _connection: connection,
            _directory: directory,
        })
    }

    /// A client declaring no capability, at the default protocol version.
    fn plain_client() -> rmcp::model::ClientConfig {
        rmcp::model::ClientConfig::new(
            rmcp::model::ClientCapabilities::default(),
            rmcp::model::Implementation::new("probe", "0.0.1"),
        )
    }

    /// The task a server answers a tool call with.
    fn working_task() -> CreateTaskResult {
        CreateTaskResult::new(Task::new(
            "task-1",
            TaskStatus::Working,
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00Z",
        ))
    }

    /// An upstream that answers each request with a result of another kind than the
    /// request reads: every forwarding handler refuses it as an unexpected response.
    #[tokio::test]
    async fn an_answer_of_another_kind_is_refused_by_every_forwarding_handler() -> TestResult {
        let answered = answered_client(plain_client(), |method| match method {
            "tools/list" => json!({"content": [{"type": "text", "text": "a tool result"}]}),
            _ => json!({"tools": []}),
        })
        .await?;
        let client = &answered.client;
        let refusals = [
            format!("{:?}", client.list_tools(None).await.err()),
            format!(
                "{:?}",
                client
                    .call_tool(CallToolRequestParams::new("search"))
                    .await
                    .err()
            ),
            format!("{:?}", client.list_resources(None).await.err()),
            format!("{:?}", client.list_resource_templates(None).await.err()),
            format!(
                "{:?}",
                client
                    .read_resource(ReadResourceRequestParams::new(TWO_CONTENT_URI))
                    .await
                    .err()
            ),
        ];
        for refusal in refusals {
            assert!(
                refusal.contains("failed the forwarded request"),
                "every handler refuses an answer of another kind: {refusal}"
            );
        }
        Ok(())
    }

    /// A task the upstream answers a tool call with reaches a client that declared tasks
    /// with the proxy's server metadata and its other fields unchanged.
    #[tokio::test]
    async fn a_task_answer_passes_through_the_proxy_to_a_client_that_declared_tasks() -> TestResult
    {
        let client = rmcp::model::ClientConfig::new(
            rmcp::model::ClientCapabilities::builder()
                .enable_tasks()
                .build(),
            rmcp::model::Implementation::new("probe", "0.0.1"),
        );
        let answered = answered_client(client, |_method| {
            serde_json::to_value(working_task()).unwrap_or_default()
        })
        .await?;

        let response = answered
            .client
            .call_tool_once(CallToolRequestParams::new("symbols"))
            .await?;

        let mut expected = working_task();
        expected.meta = Some(serde_json::from_value(json!({
            "io.modelcontextprotocol/serverInfo": {
                "name": "rift", "version": env!("CARGO_PKG_VERSION")
            }
        }))?);
        assert!(
            matches!(&response, CallToolResponse::Task(task) if *task == expected),
            "{response:?}"
        );
        Ok(())
    }

    /// An input request the upstream answers a tool call or a resource read with leaves
    /// the proxy as an input request, which rmcp then refuses to a client that did not
    /// negotiate the 2026-07-28 protocol, not as the proxy's own unexpected-response
    /// refusal.
    #[tokio::test]
    async fn an_input_required_answer_leaves_the_proxy_as_an_input_request() -> TestResult {
        let answered = answered_client(plain_client(), |_method| {
            serde_json::to_value(InputRequiredResult::from_request_state("opaque"))
                .unwrap_or_default()
        })
        .await?;
        let client = &answered.client;

        let called = client
            .call_tool_once(CallToolRequestParams::new("symbols"))
            .await;
        let read = client
            .read_resource_once(ReadResourceRequestParams::new(TWO_CONTENT_URI))
            .await;

        for refusal in [format!("{:?}", called.err()), format!("{:?}", read.err())] {
            assert!(
                refusal.contains("InputRequiredResult requires negotiated protocol version"),
                "{refusal}"
            );
        }
        Ok(())
    }
}
