//! Streamable-HTTP transport: loopback serving behind a minted bearer token.

use std::future::IntoFuture as _;
use std::net::Ipv4Addr;
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use data_encoding::BASE64URL_NOPAD;
use rift_error::{RiftError, errors};
use rift_index::{DatabaseReadings, WorkspaceIndexLimits};
use rift_protocol::configuration::ServerConfiguration;
use rift_protocol::lock::{ProductIdentity, ServerLock};
use rift_search::SearchIndex;
use rift_tracing::StoreReadings;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::RiftMcp;
use crate::identity::BuildCheckout;
pub(crate) use crate::repository_http::serve_repository_http;
use crate::repository_http::{
    RepositoryWorkspaceRegistry, WatchedConfiguration, watch_configuration,
};
use crate::server::EngineHold;
use crate::server_settings::ServerSettings;
use crate::storage::WorkspaceStorage;
use crate::validation::IndexSupervisor;

/// A route under the server's one API base path, spelled here once.
macro_rules! api_path {
    ($segment:literal) => {
        concat!("/api", $segment)
    };
}

/// Path the MCP Streamable-HTTP service is mounted at.
pub(crate) const MCP_PATH: &str = api_path!("/mcp");
/// Path an authorized `POST` stops the server through.
pub(crate) const STOP_PATH: &str = api_path!("/stop");
/// Path an authorized `GET` reads the server's work and memory through.
pub(crate) const STATUS_PATH: &str = api_path!("/status");
/// Path an authorized `POST` hands an index sync to the server through.
pub(crate) const INDEX_SYNC_PATH: &str = api_path!("/index/sync");
/// Path an authorized `GET` reads one index sync's status through, by its id.
pub(crate) const INDEX_SYNC_STATUS_PATH: &str = api_path!("/index/sync/{id}");
/// Path an authorized `POST` hands an index compaction to the server through.
pub(crate) const INDEX_COMPACT_PATH: &str = api_path!("/index/compact");
/// Path an authorized `GET` reads one index compaction's status through, by its id.
pub(crate) const INDEX_COMPACT_STATUS_PATH: &str = api_path!("/index/compact/{id}");
pub(crate) const INDEX_PRUNE_PATH: &str = api_path!("/index/prune");
pub(crate) const INDEX_PRUNE_STATUS_PATH: &str = api_path!("/index/prune/{id}");
/// Room for task, memory, and index progress fields at their largest decimal u64 values.
const STATUS_RESPONSE_BYTES_MAX: usize = 512;
/// Header selecting one workspace behind a repository server.
pub(crate) const WORKSPACE_ROOT_HEADER: &str = "x-rift-workspace-root";
/// Header naming the representation a proxy forwards of the answer it asks for.
pub(crate) const OUTPUT_HEADER: &str = "x-rift-output";
/// Value of [`OUTPUT_HEADER`] that asks for the text of an answer alone.
pub(crate) const OUTPUT_TEXT: &str = "text";
/// Header naming why a repository server refused the workspace a request names. A client
/// reads it before the body, which a refusal does not shape as the route's answer.
pub(crate) const WORKSPACE_REFUSAL_HEADER: &str = "x-rift-workspace-refusal";

/// Header naming the workspace limit of a repository server that refused a worktree.
pub(crate) const WORKSPACE_LIMIT_HEADER: &str = "x-rift-workspace-limit";
/// Header naming how many worktrees a repository server held when it refused one.
pub(crate) const WORKSPACE_HELD_HEADER: &str = "x-rift-workspace-held";

/// Why a repository server refuses to serve the workspace a request names. Every one
/// answers `409 Conflict`, except preparation, which answers `503 Service Unavailable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceRefusal {
    /// A removed or replaced workspace is releasing its retained service.
    Changing,
    /// Opening the workspace has not finished within the MCP request deadline.
    Preparing,
    /// Another process holds the workspace's lease on `.rift/server.lock`: a command that
    /// works on its databases, or the server of the folder before it became part of the
    /// repository.
    Held,
    /// The workspace's common Git directory is not the one the server serves.
    Outside,
    /// The worktree supplying server settings holds the sole place allowed by `server.workspaces = 1`.
    MainOnly,
    /// Every place of the server is taken and every worktree it holds has a read in
    /// progress, so none can leave for the worktree asked.
    Limit {
        /// The worktrees the server holds at most.
        limit: usize,
        /// The worktrees the server held when it refused.
        held: usize,
    },
}

impl WorkspaceRefusal {
    /// The header value that names this refusal.
    const fn token(self) -> &'static str {
        match self {
            Self::Changing => "changing",
            Self::Preparing => "preparing",
            Self::Held => "held",
            Self::Outside => "outside",
            Self::MainOnly => "main_only",
            Self::Limit { .. } => "limit",
        }
    }

    /// The refusal the headers of a workspace answer name.
    pub(crate) fn named_by(headers: &reqwest::header::HeaderMap) -> Option<Self> {
        let count = |name: &str| headers.get(name)?.to_str().ok()?.parse::<usize>().ok();
        match headers.get(WORKSPACE_REFUSAL_HEADER)?.as_bytes() {
            b"changing" => Some(Self::Changing),
            b"preparing" => Some(Self::Preparing),
            b"held" => Some(Self::Held),
            b"outside" => Some(Self::Outside),
            b"main_only" => Some(Self::MainOnly),
            b"limit" => Some(Self::Limit {
                limit: count(WORKSPACE_LIMIT_HEADER)?,
                held: count(WORKSPACE_HELD_HEADER)?,
            }),
            _ => None,
        }
    }

    /// What was refused and what the operator does about it.
    #[must_use]
    pub fn remedy(self) -> String {
        match self {
            Self::Changing => "the workspace folder was removed or replaced; \
                resend the same request after a short delay"
                .to_owned(),
            Self::Preparing => {
                "workspace preparation is still running; resend the same request after a \
                 short delay"
                    .to_owned()
            }
            Self::Held => {
                "another process holds this worktree's index; a rift server started before \
                 this folder became part of the repository may still serve it and leaves \
                 within seconds: retry, and if this repeats, run `rift server stop` in this \
                 folder or end that process"
                    .to_owned()
            }
            Self::Outside => {
                "this folder is outside the repository the server serves; run the command \
                 inside a worktree of that repository"
                    .to_owned()
            }
            Self::MainOnly => {
                "the worktree supplying the server settings takes the only place allowed by server.workspaces = 1; \
                 set server.workspaces to at least 2 to read another worktree"
                    .to_owned()
            }
            Self::Limit { limit, held } => format!(
                "the server holds {held} of {limit} worktrees and each has a read in \
                 progress; retry once a read ends"
            ),
        }
    }

    /// The refusal answer: the header, and a JSON body naming the refusal and its
    /// remedy, with the limit and the held count of a [`Self::Limit`].
    pub(crate) fn response(self) -> Response {
        let mut body = serde_json::json!({ "refusal": self.token(), "detail": self.remedy() });
        let mut answer = (
            if self == Self::Preparing {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::CONFLICT
            },
            [
                (
                    header::HeaderName::from_static(WORKSPACE_REFUSAL_HEADER),
                    HeaderValue::from_static(self.token()),
                ),
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                ),
            ],
        )
            .into_response();
        if let Self::Limit { limit, held } = self {
            body["limit"] = limit.into();
            body["held"] = held.into();
            let headers = answer.headers_mut();
            headers.insert(
                header::HeaderName::from_static(WORKSPACE_LIMIT_HEADER),
                HeaderValue::from(limit),
            );
            headers.insert(
                header::HeaderName::from_static(WORKSPACE_HELD_HEADER),
                HeaderValue::from(held),
            );
        }
        *answer.body_mut() = axum::body::Body::from(body.to_string());
        answer
    }
}

/// Bytes of entropy behind one minted bearer token.
const TOKEN_ENTROPY_BYTES: usize = 32;
/// The authentication scheme: the `WWW-Authenticate` refusal names it, and
/// an accepted `Authorization` value carries it before the single space.
const BEARER_SCHEME: &str = "Bearer";
/// The `Host` spellings that name the loopback the server binds.
const LOOPBACK_HOSTS: &[&str] = &["127.0.0.1", "localhost", "[::1]"];

/// Whether the served routes check the minted bearer token.
///
/// The token separates OS users sharing the machine, and the loopback bind
/// is the network boundary under either value. `Skipped` drops the token
/// check for one run, which the MCP conformance runner needs: it addresses
/// a server by URL alone and sends no `Authorization` header. The CLI
/// accepts `--auth skip` only beside `--foreground`, so no detached server
/// ever serves unchecked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TokenCheck {
    /// Every request presents `Bearer` followed by the minted token.
    #[default]
    Required,
    /// Every request that clears the loopback boundary is served, whatever
    /// it presents.
    Skipped,
}

impl TokenCheck {
    /// Whether one request's `Authorization` value passes this policy.
    fn accepts(self, authorization: Option<&str>, token: &str) -> bool {
        match self {
            Self::Required => bearer_authorized(authorization, token),
            Self::Skipped => true,
        }
    }
}

/// Serves the workspace at `root` over loopback Streamable HTTP, behind
/// `check`.
///
/// The workspace builds exactly as stdio serving does - an invalid
/// `rift.toml` still serves, refusing each request as
/// `configuration_invalid` under default policies - then a bearer token is
/// minted and the first free port of the accepted `[server]` selection is
/// bound: the pinned `port`, the configured `port_range`, or the default
/// serving range. The token is minted and published under either `check`,
/// so `rift mcp` reaches the server the same way.
/// The returned handle's listener is already accepting. Serving ends when
/// `shutdown` cancels, an authorized `POST /api/stop` arrives, or the
/// accepted `server.timeouts.idle` passes after the last authorized request
/// completes while no request remains active.
///
/// # Errors
///
/// Returns [`RiftError`] when the workspace cannot be indexed, entropy
/// for the token is unavailable, every port in the serving range is bound,
/// or the listener cannot register with the runtime.
///
/// # Cancel safety
///
/// Dropping this future discards construction; an accepted initial index
/// scan still finishes on the bounded collection lane. A returned
/// [`HttpServer`] owns the serving tasks and is driven through
/// [`HttpServer::stopped`].
///
/// The server names itself as [`BuildCheckout::Unversioned`], as
/// [`RiftMcp::build`] does.
pub async fn serve_http(
    root: &Path,
    shutdown: CancellationToken,
    check: TokenCheck,
) -> Result<HttpServer, RiftError> {
    let storage = WorkspaceStorage::open(root).await?;
    serve_http_with_storage(
        root,
        shutdown,
        storage,
        WorkspaceIndexLimits::default(),
        check,
        BuildCheckout::Unversioned,
    )
    .await
}

/// Serves HTTP through storage already opened by the serving process, under
/// explicit index bounds and one token policy, naming the build `checkout`
/// describes.
pub(crate) async fn serve_http_with_storage(
    root: &Path,
    shutdown: CancellationToken,
    storage: WorkspaceStorage,
    limits: WorkspaceIndexLimits,
    check: TokenCheck,
    checkout: BuildCheckout,
) -> Result<HttpServer, RiftError> {
    serve_http_with_storage_for_owner(
        (root, rift_protocol::identity::SymbolNamespace::Local),
        shutdown,
        storage,
        limits,
        check,
        checkout,
    )
    .await
}

pub(crate) async fn serve_http_with_storage_for_owner(
    (root, owner): (&Path, rift_protocol::identity::SymbolNamespace),
    shutdown: CancellationToken,
    storage: WorkspaceStorage,
    limits: WorkspaceIndexLimits,
    check: TokenCheck,
    checkout: BuildCheckout,
) -> Result<HttpServer, RiftError> {
    rift_tracing::info!(
        component = "mcp",
        transport = "http",
        phase = "start",
        "MCP server starting"
    );
    let logs = Some(storage.logs());
    let server =
        RiftMcp::build_with_storage_for_owner((root, owner), limits, storage, checkout).await?;
    let identity = server.product_identity().clone();
    let search_index = server.search_index_handle();
    let server_table = server.server_configuration().await;
    let supervisor = server.index_supervisor();
    let engines = server.engine_hold();
    let token = mint_token()?;
    let (port, listener) = bind_loopback_listener(server_table.serving_ports())?;
    let stop = shutdown.child_token();
    let idle = server.request_activity();
    let settings = ServerSettings::new(server_table);
    let watched = WatchedConfiguration::of_folder(root, &server, &settings);
    if matches!(check, TokenCheck::Skipped) {
        rift_tracing::warn!(
            component = "mcp",
            transport = "http",
            "the bearer token check is off for this run: every loopback request is answered"
        );
    }
    let router = authenticated_router(server, &token, check, &stop, &idle);
    let serving = tokio::spawn(
        axum::serve(listener, router)
            .with_graceful_shutdown(stop.clone().cancelled_owned())
            .into_future(),
    );
    let idle_watch = tokio::spawn(watch_idle_under(idle, settings.clone(), stop.clone()));
    // The watch ends with the stop it waits on; nothing joins it.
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
        repository_idle_watch: None,
        supervisor: Some(supervisor),
        engines: Some(engines),
        search_index: Some(search_index),
        logs,
        repository_workspaces: None,
        restart: crate::ServerRestart::default(),
    })
}

/// One serving HTTP MCP server: its address facts and its serving tasks.
#[derive(Debug)]
pub struct HttpServer {
    pub(crate) port: u16,
    pub(crate) token: String,
    pub(crate) identity: ProductIdentity,
    pub(crate) settings: ServerSettings,
    pub(crate) stop: CancellationToken,
    pub(crate) serving: JoinHandle<Result<(), std::io::Error>>,
    pub(crate) idle_watch: JoinHandle<()>,
    pub(crate) repository_idle_watch: Option<JoinHandle<()>>,
    pub(crate) supervisor: Option<IndexSupervisor>,
    pub(crate) engines: Option<Arc<EngineHold>>,
    pub(crate) search_index: Option<Arc<rift_search::SearchIndex>>,
    pub(crate) logs: Option<Arc<rift_tracing::LogStore>>,
    pub(crate) repository_workspaces: Option<Arc<RepositoryWorkspaceRegistry>>,
    pub(crate) restart: crate::ServerRestart,
}

/// The index database and the metrics database of a stopped server, closed
/// after its serving stopped.
///
/// A caller with a log drain closes them in two steps around the drain's final flush:
/// [`Self::close_search`] first, so a close failure is recorded and the flush writes it,
/// then [`Self::close_logs`] last, so the metrics database outlives every record.
#[doc(hidden)]
pub struct DeferredDatabaseShutdown(
    Option<Arc<SearchIndex>>,
    Option<Arc<rift_tracing::LogStore>>,
    Vec<Arc<DatabaseReadings>>,
    Vec<Arc<StoreReadings>>,
);

impl DeferredDatabaseShutdown {
    /// Closes the index database, then the
    /// metrics database, all by the shared stop deadline.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] if a SQLite worker or the metrics writer thread fails or
    /// cannot stop before the deadline.
    pub async fn shutdown(mut self, deadline: Instant) -> Result<(), RiftError> {
        let search = self.close_search(deadline).await;
        let logs = self.close_logs(deadline).await;
        search.and(logs)
    }

    /// Closes the index database by `deadline`.
    ///
    /// A failure is recorded as a `warn` record of the `storage` component, operation
    /// `database.close`, so a log drain still running writes it to the metrics database.
    /// A second call closes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] if a SQLite worker fails or cannot stop before `deadline`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the workers to stop on their own; the databases are not
    /// closed again.
    pub async fn close_search(&mut self, deadline: Instant) -> Result<(), RiftError> {
        let Some(search_index) = self.0.take() else {
            return Ok(());
        };
        self.retain_readings(search_index.database_readings());
        let result = stop_stage("SQLite worker shutdown", deadline, async {
            search_index.shutdown(deadline).await.map_err(|error| {
                rift_tracing::warn!(
                    component = "storage",
                    operation = "database.close",
                    %error,
                    "the index database did not close"
                );
                errors::mcp::http_serve_failed()
                    .operation("SQLite worker shutdown")
                    .cause(error)
                    .error()
            })
        })
        .await;
        self.retain_readings(search_index.database_readings());
        result
    }

    /// Retains each database's readings owner once, without retaining its worker.
    fn retain_readings(&mut self, readings: Vec<Arc<DatabaseReadings>>) {
        for reading in readings {
            if !self.2.iter().any(|held| Arc::ptr_eq(held, &reading)) {
                self.2.push(reading);
            }
        }
    }

    /// Closes the metrics database by `deadline`, when it opened.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] if the metrics writer thread fails or outlasts `deadline`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the close is queued leaves the writer thread to close.
    pub async fn close_logs(&mut self, deadline: Instant) -> Result<(), RiftError> {
        let logs = self.1.take();
        if let Some(store) = &logs {
            self.3.push(store.readings());
        }
        close_logs(logs.as_deref(), deadline).await
    }
}

/// Runs one stage of a server stop inside a `server.stop` span and records how it ended.
///
/// The span's close carries the stage's elapsed time. The `stop stage ended` record
/// carries the stage's name, what it left of the stop's shared `deadline`, its outcome,
/// and, for a failure, the error and its causes, so a stop that leaves with a failure
/// names the stage that returned it. The outcome is `ok` for a stage that succeeded inside
/// `deadline`, `timeout` at `warn` for one that succeeded with nothing of it left, such as
/// a database close whose thread outlasted it, and `error` at `warn` for a failure;
/// only a failure reaches the caller as an error. The span records its opening too, so a
/// stage the process never finishes still names itself, and the stage the deadline
/// expired in publishes the table of operations in flight with the reason `stop deadline`.
///
/// # Errors
///
/// Returns the error `work` returned, unchanged.
///
/// # Cancel safety
///
/// Dropping the future drops `work` and records nothing.
#[doc(hidden)]
pub async fn stop_stage<Value>(
    stage: &'static str,
    deadline: Instant,
    work: impl std::future::Future<Output = Result<Value, RiftError>>,
) -> Result<Value, RiftError> {
    rift_tracing::traced!(
        component = "mcp",
        operation = "server.stop",
        open = true,
        stage = stage,
        async move {
            let deadline_ahead = Instant::now() < deadline;
            let outcome = work.await;
            let now = Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            // The stage the shared deadline expired in publishes the operations still open:
            // what it, and every stage after it, met unfinished. A stage that starts past
            // the deadline publishes nothing, so one stop publishes once.
            if deadline_ahead && deadline <= now {
                rift_tracing::warn_in_flight("stop deadline");
            }
            match &outcome {
                Ok(_) if remaining.is_zero() => rift_tracing::warn!(
                    component = "mcp",
                    operation = "server.stop",
                    stage,
                    ?remaining,
                    outcome = "timeout",
                    "stop stage ended"
                ),
                Ok(_) => rift_tracing::info!(
                    component = "mcp",
                    operation = "server.stop",
                    stage,
                    ?remaining,
                    outcome = "ok",
                    "stop stage ended"
                ),
                Err(error) => {
                    let causes = rift_error::causes(error).join(": ");
                    rift_tracing::warn!(
                        component = "mcp",
                        operation = "server.stop",
                        stage,
                        ?remaining,
                        outcome = "error",
                        %error,
                        causes,
                        "stop stage ended"
                    );
                }
            }
            outcome
        }
    )
    .await
}

/// Closes the metrics database by `deadline`, when it opened.
///
/// The close runs as a `database.close` operation with `open = true`, so its opening and
/// its end are both recorded. A deadline that passes in any close stage does not fail
/// the stage: it is recorded as a `warn` `database.close` record naming the close stage and
/// its time, and the next open recovers the log.
pub(crate) async fn close_logs(
    logs: Option<&rift_tracing::LogStore>,
    deadline: Instant,
) -> Result<(), RiftError> {
    match logs {
        Some(logs) => {
            stop_stage("metrics database close", deadline, async {
                // The close runs as a `database.close` operation: it records its opening,
                // sits in the table of operations in flight while the writer thread runs
                // it, and ends with its outcome.
                rift_tracing::traced!(
                    component = "storage",
                    operation = "database.close",
                    database = "metrics",
                    open = true,
                    async { logs.close(deadline).await }
                )
                .await
                .map(|closed| match closed {
                    rift_tracing::StoreClose::Closed(checkpoint) => rift_tracing::info!(
                        component = "storage",
                        operation = "database.close",
                        database = "metrics",
                        log = checkpoint.log(),
                        checkpointed = checkpoint.checkpointed(),
                        elapsed_ms = elapsed_ms(checkpoint.elapsed()),
                        "database closed; the write-ahead log stays for the next open"
                    ),
                    rift_tracing::StoreClose::Timeout { stage, elapsed } => {
                        rift_tracing::warn!(
                            component = "storage",
                            operation = "database.close",
                            database = "metrics",
                            stage,
                            elapsed_ms = elapsed_ms(elapsed),
                            "database close outlasted the shutdown deadline; the \
                                 write-ahead log stays for the next open"
                        );
                    }
                })
                .map_err(|error| {
                    errors::mcp::http_serve_failed()
                        .operation("metrics database close")
                        .cause(error)
                        .error()
                })
            })
            .await
        }
        None => Ok(()),
    }
}

impl HttpServer {
    /// The loopback port the server accepts requests on.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The bearer token every request must present.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Exact identity advertised by this server.
    #[must_use]
    pub(crate) fn product_identity(&self) -> &ProductIdentity {
        &self.identity
    }

    /// The mark the server sets when it stops to restart.
    #[must_use]
    pub fn restart(&self) -> crate::ServerRestart {
        self.restart.clone()
    }

    /// The `[server]` table the server runs with now.
    #[must_use]
    pub(crate) fn server_configuration(&self) -> ServerConfiguration {
        self.settings.current()
    }

    /// Waits until the server stopped and its index supervisor shut down,
    /// bounded by `budget` from the moment the stop began.
    ///
    /// Resolves after the stop began - the external shutdown token, an
    /// authorized `POST /api/stop`, or the idle timeout cancels this server's
    /// token - or after the serve loop ended on its own I/O failure, which
    /// cancels nothing. The deadline is derived there, so the span the server
    /// spent listening never spends it. The stop waits on no client: it
    /// cancels the serve loop, which closes the listener and tells every open
    /// connection to close, and a connection a client still holds ends with
    /// the process. The engines' shutdown and the index supervisor's join run
    /// under that one deadline: each stage takes only what the one before it
    /// left, and a stage that outlasts it is not waited on. The returned
    /// deadline is that same instant, so the caller's later stop stages share
    /// it.
    ///
    /// The retired supervisor's published index is released on the blocking
    /// pool after shutdown. Its data can take longer to free than serving took
    /// to stop; the runtime owns that release while the caller completes its
    /// later stop stages.
    ///
    /// A supervisor still running at the deadline is aborted and its stage ends
    /// with the outcome `timeout`, which fails nothing.
    ///
    /// # Errors
    ///
    /// The second tuple element carries [`RiftError`] when the serve loop ended
    /// on its own failure before the stop, or a serving task or the supervisor
    /// failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future detaches the serving tasks; a shutdown already
    /// triggered still completes in the background.
    pub async fn stopped(self, budget: Duration) -> (Instant, Result<(), RiftError>) {
        let (deadline, stopped, database) =
            self.stopped_before_database(budget, Duration::ZERO).await;
        let database = database.shutdown(deadline).await;
        (deadline, stopped.and(database))
    }

    /// Stops serving and index lanes, leaving SQLite open for final log writes.
    ///
    /// As the stop begins it publishes the table of operations in flight with the reason
    /// `stop`, so the store holds what was still running when the stop arrived.
    ///
    /// Every stage here ends by `reserve` before the returned deadline: the caller's
    /// database close and final log flush keep that share of `budget` however long a stage
    /// here runs. The stages' bound is `budget - reserve` from where the stop began,
    /// saturating at zero, so a `reserve` at or past `budget` leaves these stages nothing
    /// and never moves the bound before the stop began. A supervisor still running at
    /// that bound is aborted, and its stage ends with the outcome `timeout` and the table
    /// of operations in flight, the form a close whose thread outlasts its bound uses.
    #[doc(hidden)]
    pub async fn stopped_before_database(
        self,
        budget: Duration,
        reserve: Duration,
    ) -> (Instant, Result<(), RiftError>, DeferredDatabaseShutdown) {
        let mut serving = self.serving;
        let ended_before_the_stop = tokio::select! {
            outcome = &mut serving => Some(outcome),
            () = self.stop.cancelled() => None,
        };
        // The stop's deadline starts where the stop began: one derived where
        // the server began listening is already spent when the stop arrives.
        let stop_began = Instant::now();
        let deadline = stop_began + budget;
        let stages_deadline = stop_began + budget.saturating_sub(reserve);
        rift_tracing::info!(
            component = "mcp",
            operation = "server.stop",
            ?budget,
            "MCP server stopping"
        );
        rift_tracing::publish_in_flight("stop");
        // The serve loop can end on its own I/O error, where nothing has
        // cancelled the token yet; cancelling here unblocks the idle watch
        // on every path.
        self.stop.cancel();
        let serve_result = stopped_serving(ended_before_the_stop, serving, stages_deadline).await;
        let idle_outcome = stop_stage("idle watch task", stages_deadline, async {
            self.idle_watch.await.map_err(|error| {
                errors::mcp::http_serve_failed()
                    .operation("idle watch task")
                    .source(error)
                    .error()
            })
        })
        .await;
        let repository_idle_outcome = match self.repository_idle_watch {
            Some(watch) => stopped_repository_idle_watch(watch, stages_deadline).await,
            None => Ok(()),
        };
        let engines_stopped = match self.engines {
            Some(engines) => stop_stage("engines shutdown", stages_deadline, async {
                tokio::time::timeout_at(stages_deadline, engines.shutdown())
                    .await
                    .map_err(|error| {
                        errors::mcp::http_serve_failed()
                            .operation("engines shutdown")
                            .source(error)
                            .error()
                    })
            })
            .await
            .is_ok(),
            None => true,
        };
        let supervisor_outcome = if let Some(supervisor) = self.supervisor.as_ref() {
            // An aborted supervisor fails nothing: its stage ends `timeout` with nothing of
            // `stages_deadline` left, and the stop goes on to the caller's database close
            // and log flush.
            stop_stage("index supervisor shutdown", stages_deadline, async {
                supervisor.joined_by(stages_deadline).await.map(|_join| ())
            })
            .await
        } else {
            Ok(())
        };
        // The readings of the workspace databases this stage closes stay with the caller,
        // as those of the process's own databases do.
        let (repository_outcome, workspace_readings) = match self.repository_workspaces {
            Some(registry) => {
                let outcome = stop_stage(
                    "repository workspaces shutdown",
                    stages_deadline,
                    registry.shutdown(stages_deadline),
                )
                .await;
                (outcome, registry.take_stopped_readings())
            }
            None => (Ok(()), crate::repository_http::StoppedReadings::default()),
        };
        // The last supervisor can own the whole published index. Freeing it here
        // would block this future before the caller drains logs and releases its
        // election. Tokio owns the detached release; an embedded runtime reclaims
        // it, and the foreground CLI already exits without waiting on its pool.
        if let Some(supervisor) = self.supervisor {
            drop(tokio::task::spawn_blocking(move || drop(supervisor)));
        }
        let outcome = stop_outcome_label(
            supervisor_outcome.is_ok()
                && repository_outcome.is_ok()
                && serve_result.is_ok()
                && engines_stopped,
        );
        rift_tracing::info!(
            component = "mcp",
            transport = "http",
            outcome,
            "MCP server stopped"
        );
        let stopped = supervisor_outcome
            .and(repository_outcome)
            .and(repository_idle_outcome)
            .and(serve_result)
            .and(idle_outcome);
        (
            deadline,
            stopped,
            DeferredDatabaseShutdown(
                self.search_index,
                self.logs,
                workspace_readings.index,
                workspace_readings.metrics,
            ),
        )
    }
}

/// The serving stage of a stop: the serve loop's own outcome when it ended before the
/// stop, or else the serve loop cancelled at once.
///
/// The cancel waits on no connected client, so no client can fail or hold the stop. The
/// listener closes with the loop, every open connection is told to close, and a
/// connection a client still holds ends with the process.
async fn stopped_serving(
    ended_before_the_stop: Option<Result<Result<(), std::io::Error>, tokio::task::JoinError>>,
    serving: JoinHandle<Result<(), std::io::Error>>,
    deadline: Instant,
) -> Result<(), RiftError> {
    stop_stage("http serve loop", deadline, async {
        if let Some(outcome) = ended_before_the_stop {
            classify_serve_outcome(outcome)
        } else {
            serving.abort();
            Ok(())
        }
    })
    .await
}

/// Joins the repository idle watch by `deadline`, aborting a watch that outlasts it.
async fn stopped_repository_idle_watch(
    mut watch: JoinHandle<()>,
    deadline: Instant,
) -> Result<(), RiftError> {
    match tokio::time::timeout_at(deadline, &mut watch).await {
        Ok(outcome) => outcome.map_err(|error| {
            errors::mcp::http_serve_failed()
                .operation("workspace idle watch task")
                .source(error)
                .error()
        }),
        Err(error) => {
            watch.abort();
            let _ = watch.await;
            errors::mcp::http_serve_failed()
                .operation("workspace idle watch task")
                .source(error)
                .fail()
        }
    }
}

/// Maps the joined serve loop outcome onto the transport failure taxonomy:
/// the loop's own I/O failure names the serve loop, a panicked or aborted
/// serving task names the task.
fn classify_serve_outcome(
    outcome: Result<Result<(), std::io::Error>, tokio::task::JoinError>,
) -> Result<(), RiftError> {
    match outcome {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => errors::mcp::http_serve_failed()
            .operation("http serve loop")
            .source(error)
            .fail(),
        Err(error) => errors::mcp::http_serve_failed()
            .operation("http serve task")
            .source(error)
            .fail(),
    }
}

/// The stop log's outcome field for whether every part shut down cleanly.
/// `elapsed` in whole milliseconds, as the `elapsed_ms` field of a record.
fn elapsed_ms(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

fn stop_outcome_label(stopped_cleanly: bool) -> &'static str {
    if stopped_cleanly { "ok" } else { "error" }
}

/// Mints one bearer token: 32 random bytes as unpadded base64url.
///
/// The encoding fixes the length: `TOKEN_ENTROPY_BYTES` entropy bytes
/// spell exactly [`rift_protocol::lock::SERVER_TOKEN_LENGTH`] base64url
/// characters.
pub(crate) fn mint_token() -> Result<String, RiftError> {
    Ok(BASE64URL_NOPAD.encode(&token_entropy("token mint")?))
}

/// Reads 32 entropy bytes from the operating system for the named operation.
pub(crate) fn token_entropy(operation: &str) -> Result<[u8; TOKEN_ENTROPY_BYTES], RiftError> {
    let mut entropy = [0_u8; TOKEN_ENTROPY_BYTES];
    getrandom::fill(&mut entropy).map_err(|error| {
        errors::mcp::http_serve_failed()
            .operation(operation)
            .source(error)
            .error()
    })?;
    Ok(entropy)
}

/// The first port in `ports` that `bind` accepts, with what it bound.
///
/// A port `bind` refuses for any reason is skipped. The walk is bounded by
/// the range itself; the typed failure names the exhausted range when every
/// port refused, and the port when the range is one port another process uses.
fn bind_first_free<Listener>(
    ports: RangeInclusive<u16>,
    mut bind: impl FnMut(u16) -> std::io::Result<Listener>,
) -> Result<(u16, Listener), RiftError> {
    let (port_min, port_max) = (*ports.start(), *ports.end());
    let mut in_use = false;
    for port in ports {
        match bind(port) {
            Ok(listener) => return Ok((port, listener)),
            Err(error) => in_use = error.kind() == std::io::ErrorKind::AddrInUse,
        }
    }
    if port_min == port_max && in_use {
        return errors::mcp::http_port_in_use().port(port_min).fail();
    }
    errors::mcp::http_ports_exhausted()
        .port_min(port_min)
        .port_max(port_max)
        .fail()
}

/// Binds the first free loopback port of the accepted selection for the
/// runtime.
pub(crate) fn bind_loopback_listener(
    ports: RangeInclusive<u16>,
) -> Result<(u16, tokio::net::TcpListener), RiftError> {
    let (port, listener) = bind_first_free(ports, |port| {
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
    })?;
    listener.set_nonblocking(true).map_err(|error| {
        errors::mcp::http_serve_failed()
            .operation("listener nonblocking mode")
            .source(error)
            .error()
    })?;
    let listener = tokio::net::TcpListener::from_std(listener).map_err(|error| {
        errors::mcp::http_serve_failed()
            .operation("listener runtime registration")
            .source(error)
            .error()
    })?;
    Ok((port, listener))
}

/// Assembles the routes over one served workspace, behind `check` and the
/// loopback boundary.
///
/// Requests run statelessly: the service clones the server per request, and
/// no session is ever created.
fn authenticated_router(
    server: RiftMcp,
    token: &str,
    check: TokenCheck,
    stop: &CancellationToken,
    idle: &Arc<IdleTracker>,
) -> Router {
    let syncs = crate::index_sync::ServedSyncs::new(server.clone(), Arc::clone(idle));
    let compactions =
        crate::index_compact::ServedCompactions::new(server.clone(), Arc::clone(idle));
    let prunes = crate::index_prune::router(crate::index_prune::ServedPrunes::new(
        server.clone(),
        Arc::clone(idle),
    ));
    let status_server = server.clone();
    let status_syncs = syncs.clone();
    let mcp_service = StreamableHttpService::new(
        move || Ok(server.for_request()),
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_cancellation_token(stop.child_token()),
    );
    let gate = RequestGate {
        token: Arc::from(token),
        check,
        idle: Arc::clone(idle),
    };
    let status_idle = Arc::clone(idle);
    let syncs = Router::new()
        .route(INDEX_SYNC_PATH, post(crate::index_sync::start_sync))
        .route(INDEX_SYNC_STATUS_PATH, get(crate::index_sync::sync_status))
        .with_state(syncs);
    let compactions = Router::new()
        .route(
            INDEX_COMPACT_PATH,
            post(crate::index_compact::start_compact),
        )
        .route(
            INDEX_COMPACT_STATUS_PATH,
            get(crate::index_compact::compact_status),
        )
        .with_state(compactions);
    Router::new()
        .nest_service(MCP_PATH, mcp_service)
        .layer(middleware::map_response(server_result_metadata))
        .route(STOP_PATH, post(stop_server))
        .route(
            STATUS_PATH,
            get(move || {
                let server = status_server.clone();
                let syncs = status_syncs.clone();
                let idle = Arc::clone(&status_idle);
                async move {
                    let mut status = server_status(&idle, server.collection_gate().memory.limit());
                    let mut index = server.index_status().await;
                    if let Some(sync) = syncs.running() {
                        index.indexing = true;
                        index.step = sync.reached.last().copied();
                    }
                    status.index = Some(index);
                    status_document(&status)
                }
            }),
        )
        .with_state(stop.clone())
        .merge(syncs)
        .merge(compactions)
        .merge(prunes)
        .layer(middleware::from_fn_with_state(gate, authorize_request))
        .layer(middleware::from_fn(guard_loopback_boundary))
        .layer(middleware::from_fn(problem_details))
}

/// rmcp's HTTP service requires a `ServerHandler`, so results receive the same
/// metadata and bounded skill URI refusals as stdio at the HTTP response boundary.
/// A notification or request before the result makes rmcp fall back to
/// `text/event-stream`, which this middleware passes through without adding metadata.
/// Only the `subscriptions/listen` stream sends such messages, and rmcp names the server
/// in its final result.
pub(crate) async fn server_result_metadata(response: Response) -> Response {
    if response.headers().get(header::CONTENT_TYPE)
        != Some(&HeaderValue::from_static("application/json"))
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(mut message) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    if let Some(result) = message.get_mut("result") {
        if crate::output::result_metadata(result).is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    } else if message
        .pointer("/error/code")
        .and_then(serde_json::Value::as_i64)
        == Some(i64::from(rmcp::model::ErrorCode::INVALID_PARAMS.0))
        && let Some(text) = message.pointer_mut("/error/message")
        && let Some(bounded) = text.as_str().and_then(crate::skills::bounded_uri_refusal)
    {
        *text = serde_json::Value::String(bounded);
    } else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, axum::body::Body::from(message.to_string()))
}

/// Media type of an RFC 9457 problem details body.
const PROBLEM_MEDIA_TYPE: &str = "application/problem+json";
/// Most bytes of a refusal's text read into a problem's `detail`.
const PROBLEM_DETAIL_BYTES_MAX: usize = 4096;

/// Answers a client error that carries no media type, such as the MCP transport's `406`
/// for a missing `Accept` or `415` for a missing `Content-Type`, as `application/problem+json`
/// whose `detail` holds the refusal's text. An answer naming its media type, such as a
/// JSON-RPC error, passes unchanged.
pub(crate) async fn problem_details(request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    let status = response.status();
    if !status.is_client_error() || response.headers().contains_key(header::CONTENT_TYPE) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let text = axum::body::to_bytes(body, PROBLEM_DETAIL_BYTES_MAX * 4)
        .await
        .unwrap_or_default();
    let title = status.canonical_reason().unwrap_or("Client Error");
    let mut detail = String::from_utf8_lossy(&text).trim().to_owned();
    if detail.len() > PROBLEM_DETAIL_BYTES_MAX {
        let mut end = PROBLEM_DETAIL_BYTES_MAX;
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
    }
    if detail.is_empty() {
        title.clone_into(&mut detail);
    }
    let body = serde_json::json!({
        "type": "about:blank",
        "title": title,
        "status": status.as_u16(),
        "detail": detail,
    })
    .to_string();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(PROBLEM_MEDIA_TYPE),
    );
    Response::from_parts(parts, axum::body::Body::from(body))
}

/// Refuses requests whose `Host` or `Origin` reaches past the loopback.
///
/// A remote page can reach a loopback port through DNS rebinding - its own
/// name resolving here - or issue a request carrying its own origin. The
/// server accepts only a loopback `Host`, and only a loopback `Origin` when
/// one is present; non-browser MCP clients omit `Origin` and pass. The
/// guard runs before authentication on every route, so the boundary holds
/// for the stop route as well as the MCP service.
pub(crate) async fn guard_loopback_boundary(request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host_accepted = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(host_is_loopback);
    if !host_accepted {
        return boundary_refusal("Host");
    }
    let origin_accepted = match headers.get(header::ORIGIN) {
        None => true,
        Some(value) => value.to_str().is_ok_and(origin_is_loopback),
    };
    if !origin_accepted {
        return boundary_refusal("Origin");
    }
    next.run(request).await
}

/// The `400` refusal naming the header that reached past the loopback.
fn boundary_refusal(header_name: &'static str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        format!("{header_name} header does not name the loopback this server binds"),
    )
        .into_response()
}

/// Whether a `Host` value names the loopback, with or without a port.
///
/// A bracketed IPv6 host keeps its brackets; otherwise a trailing
/// all-digit `:port` is cut before the comparison, and a non-numeric tail
/// stays part of the name and fails it.
fn host_is_loopback(host: &str) -> bool {
    let name = match host.find(']') {
        Some(bracket_end) => &host[..=bracket_end],
        None => host
            .rsplit_once(':')
            .filter(|(_, port)| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
            .map_or(host, |(name, _)| name),
    };
    let name = name.to_ascii_lowercase();
    LOOPBACK_HOSTS.contains(&name.as_str())
}

/// Whether an `Origin` value names a loopback `http` or `https` origin.
fn origin_is_loopback(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    let scheme_known = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    scheme_known && host_is_loopback(rest)
}

/// Requests the same shutdown an external cancel performs.
///
/// Repeats answer identically: cancellation is idempotent.
async fn stop_server(State(stop): State<CancellationToken>) -> StatusCode {
    stop.cancel();
    StatusCode::ACCEPTED
}

/// The server's work and memory, from its request tracker and its own instruments: both
/// worker lanes' `worker_pool.permit.count` and the server's live memory use
/// across its heap and language servers. A status request is
/// never tracked, so it neither counts itself nor delays the idle deadline.
pub(crate) fn server_status(
    idle: &IdleTracker,
    memory_limit_bytes: u64,
) -> rift_protocol::lock::ServerStatus {
    let requests = idle.active_requests();
    let snapshot = rift_tracing::process_readings().map(|readings| readings.collect());
    let reading = |name: &str, labels: &[(&str, &str)]| {
        snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.sum(name, labels))
    };
    let used = reading(
        "worker_pool.permit.count",
        &[("worker_pool.permit.state", "used")],
    )
    .unwrap_or(0);
    let available = reading(
        "worker_pool.permit.count",
        &[("worker_pool.permit.state", "available")],
    )
    .unwrap_or(0);
    rift_protocol::lock::ServerStatus {
        index: None,
        tasks: rift_protocol::lock::ServerTasks {
            running: u64::try_from(requests)
                .unwrap_or(u64::MAX)
                .saturating_add(used),
            idle: available,
        },
        memory_bytes: Some(rift_tracing::server_memory_bytes()),
        memory_limit_bytes,
        held_workspaces: None,
    }
}

/// One status as the `application/json` answer of the status route.
pub(crate) fn status_document(status: &rift_protocol::lock::ServerStatus) -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        serde_json::to_string(status).unwrap_or_default(),
    )
        .into_response()
}

/// Reads the status of the server `lock` records, with the token it records and the index
/// status of the workspace at `root`; absent when the server does not answer within
/// [`STOP_REQUEST_TIMEOUT`] or answers anything else.
pub async fn request_status(
    lock: &ServerLock,
    root: &Path,
) -> Option<rift_protocol::lock::ServerStatus> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STOP_REQUEST_TIMEOUT)
        .build()
        .ok()?;
    request_status_with(&client, lock, root).await
}

/// Reads status using the caller's client, without admitting a workspace.
pub(crate) async fn request_status_with(
    client: &reqwest::Client,
    lock: &ServerLock,
    root: &Path,
) -> Option<rift_protocol::lock::ServerStatus> {
    let mut response = crate::served_jobs::for_workspace(
        client.get(format!("http://127.0.0.1:{}{STATUS_PATH}", lock.port)),
        root,
    )
    .bearer_auth(&lock.token)
    .send()
    .await
    .ok()?
    .error_for_status()
    .ok()?;
    if response
        .content_length()
        .is_some_and(|length| length > STATUS_RESPONSE_BYTES_MAX as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > STATUS_RESPONSE_BYTES_MAX - body.len() {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

/// Bound on one stop request: connect, send, and read the answer.
pub const STOP_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a stop request did not reach a server that accepted it.
#[derive(Debug)]
pub enum StopRequestFailure {
    /// The request could not be built or sent, or its answer could not be read.
    Failed(reqwest::Error),
    /// The server answered with something other than acceptance.
    Refused(reqwest::StatusCode),
}

/// Asks the server `lock` records to stop, through its authorized `POST /api/stop`.
///
/// The server answers `202 Accepted` and starts the same shutdown an interrupt does; a
/// repeated request answers the same way. A refused connect counts as accepted: nothing
/// listens on the recorded port, so the server has already left. The request carries the
/// token `lock` records, so it stops that one server and no other: a server started after
/// it mints another token and refuses this one.
///
/// # Errors
///
/// Returns [`StopRequestFailure::Refused`] for any answer but acceptance, and
/// [`StopRequestFailure::Failed`] when the request outlives [`STOP_REQUEST_TIMEOUT`] or
/// fails for any other reason than a refused connect.
///
/// # Cancel safety
///
/// Dropping this future abandons the request; a request the server already received still
/// stops it.
pub async fn request_stop(lock: &ServerLock) -> Result<(), StopRequestFailure> {
    // The server listens on the loopback; a proxy variable must not route the request away.
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STOP_REQUEST_TIMEOUT)
        .build()
        .map_err(StopRequestFailure::Failed)?;
    let answer = client
        .post(format!("http://127.0.0.1:{}{STOP_PATH}", lock.port))
        .bearer_auth(&lock.token)
        .send()
        .await;
    match answer {
        Ok(response) if response.status() == reqwest::StatusCode::ACCEPTED => Ok(()),
        Ok(response) => Err(StopRequestFailure::Refused(response.status())),
        Err(error) if error.is_connect() => Ok(()),
        Err(error) => Err(StopRequestFailure::Failed(error)),
    }
}

/// Per-request policy shared by every route: the token requests must
/// present, whether that token is checked at all, and the activity instant
/// served requests refresh.
#[derive(Clone, Debug)]
pub(crate) struct RequestGate {
    pub(crate) token: Arc<str>,
    pub(crate) check: TokenCheck,
    pub(crate) idle: Arc<IdleTracker>,
}

/// Refuses requests the token policy does not accept, tracking every
/// request that passes, except a status request, until its response completes.
///
/// The token separates OS users sharing the machine; the loopback bind is
/// the network boundary.
pub(crate) async fn authorize_request(
    State(gate): State<RequestGate>,
    request: Request,
    next: Next,
) -> Response {
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if !gate.check.accepts(authorization, &gate.token) {
        return unauthorized();
    }
    // A status request reads the tracker; counting it would make every listing a
    // running request and push back the idle deadline it reports on.
    if request.uri().path() == STATUS_PATH {
        return next.run(request).await;
    }
    let activity = gate.idle.begin();
    let response = next.run(request).await;
    drop(activity);
    response
}

/// Whether an `Authorization` value presents exactly `Bearer` plus `token`.
///
/// Equal-length comparison touches every byte, so a refusal's timing does
/// not reveal how much of the token matched. The earlier returns reveal
/// only the request's own shape - a missing scheme or a wrong length -
/// never a token byte.
fn bearer_authorized(authorization: Option<&str>, token: &str) -> bool {
    let Some(presented) = authorization
        .and_then(|value| value.strip_prefix(BEARER_SCHEME))
        .and_then(|schemed| schemed.strip_prefix(' '))
    else {
        return false;
    };
    if presented.len() != token.len() {
        return false;
    }
    presented
        .bytes()
        .zip(token.bytes())
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        })
        == 0
}

/// The `401` refusal naming the scheme a caller must authenticate with.
fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static(BEARER_SCHEME),
        )],
    )
        .into_response()
}

/// Authorized-request state used by the idle watcher.
#[derive(Debug)]
struct IdleState {
    /// Instant when serving started or last authorized request completed. Background work
    /// that ends never moves it.
    last_activity: Instant,
    /// Instant the last authorized request completed: absent until one did. Unlike
    /// `last_activity`, the start of the server is no read.
    last_read: Option<Instant>,
    /// Authorized requests that started but have not completed.
    active_requests: usize,
    /// Background jobs (syncs, compactions) that started but have not ended.
    active_background: usize,
}

/// Tracks active authorized requests and the last completed activity.
#[derive(Debug)]
pub(crate) struct IdleTracker {
    state: Mutex<IdleState>,
    changed: Notify,
}

impl IdleTracker {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(IdleState {
                last_activity: Instant::now(),
                last_read: None,
                active_requests: 0,
                active_background: 0,
            }),
            changed: Notify::new(),
        }
    }

    /// Counts the idle time from now. The holder of the tracker calls it once, when it begins
    /// to serve: its start before that is no idle time, and takes seconds on a busy system.
    pub(crate) fn begin_serving(&self) {
        self.lock_state().last_activity = Instant::now();
    }

    /// Starts one authorized request. Dropping returned guard records completion.
    pub(crate) fn begin(&self) -> ActiveRequest<'_> {
        self.start();
        ActiveRequest { idle: self }
    }

    /// Starts one background job: a sync or a compaction. It keeps the server from going
    /// idle while it runs, and its end is no read, so it moves no idle deadline.
    pub(crate) fn begin_background(&self) -> ActiveBackground<'_> {
        let mut state = self.lock_state();
        state.active_background = state
            .active_background
            .checked_add(1)
            .expect("active background job count must fit usize");
        drop(state);
        self.changed.notify_waiters();
        ActiveBackground { idle: self }
    }

    pub(crate) fn start(&self) {
        let mut state = self.lock_state();
        state.active_requests = state
            .active_requests
            .checked_add(1)
            .expect("active authorized request count must fit usize");
        drop(state);
        self.changed.notify_waiters();
    }

    /// Records one authorized request completion.
    pub(crate) fn finish(&self) {
        let mut state = self.lock_state();
        state.active_requests = state
            .active_requests
            .checked_sub(1)
            .expect("an active authorized request must complete once");
        state.last_activity = Instant::now();
        state.last_read = Some(state.last_activity);
        drop(state);
        self.changed.notify_waiters();
    }

    /// Records one background job's end: the job leaves no mark on the idle deadline.
    fn finish_background(&self) {
        let mut state = self.lock_state();
        state.active_background = state
            .active_background
            .checked_sub(1)
            .expect("an active background job must complete once");
        drop(state);
        self.changed.notify_waiters();
    }

    /// Authorized requests and background jobs that started but have not completed.
    pub(crate) fn active_requests(&self) -> usize {
        let state = self.lock_state();
        state.active_requests + state.active_background
    }

    /// The instant the server becomes idle, absent while an authorized request or a
    /// background job remains active.
    pub(crate) fn idle_deadline(&self, idle_timeout: Duration) -> Option<Instant> {
        let state = self.lock_state();
        (state.active_requests == 0 && state.active_background == 0)
            .then_some(state.last_activity + idle_timeout)
    }

    /// The instant a worktree counts as unread, absent while a request remains active.
    /// Background jobs do not hold it: they are no read.
    pub(crate) fn unread_deadline(&self, idle_timeout: Duration) -> Option<Instant> {
        let state = self.lock_state();
        (state.active_requests == 0).then_some(state.last_activity + idle_timeout)
    }

    /// Whether an authorized request is in progress: a read is under way.
    pub(crate) fn is_reading(&self) -> bool {
        self.lock_state().active_requests > 0
    }

    /// When the last authorized request ended, absent when none ever did.
    pub(crate) fn last_read(&self) -> Option<Instant> {
        self.lock_state().last_read
    }

    /// Waits until no authorized request or background job is active, at most `bound`. Answers
    /// whether the server settled; `false` means the bound passed first.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future ends the wait; it changes no state.
    pub(crate) async fn settled(&self, bound: Duration) -> bool {
        let deadline = Instant::now() + bound;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let quiet = {
                let state = self.lock_state();
                state.active_requests == 0 && state.active_background == 0
            };
            if quiet {
                return true;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return false;
            }
        }
    }

    /// The tracked state, recovered from a poisoned lock: the stored
    /// value is plain data, valid regardless of a panicked writer.
    fn lock_state(&self) -> MutexGuard<'_, IdleState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// One active authorized request. Completion is cancellation-safe.
pub(crate) struct ActiveRequest<'a> {
    idle: &'a IdleTracker,
}

/// One background job counted active until it drops, without a mark on the idle deadline.
pub(crate) struct ActiveBackground<'a> {
    idle: &'a IdleTracker,
}

impl Drop for ActiveBackground<'_> {
    fn drop(&mut self) {
        self.idle.finish_background();
    }
}

impl Drop for ActiveRequest<'_> {
    fn drop(&mut self) {
        self.idle.finish();
    }
}

/// Cancels `stop` once `idle_timeout` passes after the last authorized request
/// completes while no request remains active.
///
/// Each turn waits for shutdown, activity state change, or current idle deadline.
/// Active requests have no idle deadline; last completion starts one.
///
/// # Cancel safety
///
/// Dropping this future ends the watch without cancelling `stop`.
pub(crate) async fn watch_idle(
    idle: Arc<IdleTracker>,
    idle_timeout: Duration,
    stop: CancellationToken,
) {
    loop {
        let changed = idle.changed.notified();
        tokio::pin!(changed);
        if let Some(deadline) = idle.idle_deadline(idle_timeout) {
            tokio::select! {
                () = stop.cancelled() => return,
                () = &mut changed => continue,
                () = tokio::time::sleep_until(deadline) => {}
            }
        } else {
            tokio::select! {
                () = stop.cancelled() => return,
                () = &mut changed => continue,
            }
        }
        if idle
            .idle_deadline(idle_timeout)
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            stop.cancel();
            return;
        }
    }
}

/// Runs [`watch_idle`] for a server that begins to serve now, under the idle timeout in force.
/// When the server takes over another timeout, the watch goes on from the last request.
///
/// # Cancel safety
///
/// Dropping this future ends the watch without cancelling `stop`.
pub(crate) async fn watch_idle_under(
    idle: Arc<IdleTracker>,
    settings: ServerSettings,
    stop: CancellationToken,
) {
    idle.begin_serving();
    let mut changes = settings.subscribe();
    loop {
        let timeout = crate::server_settings::idle_timeout(&changes.borrow_and_update());
        tokio::select! {
            () = watch_idle(Arc::clone(&idle), timeout, stop.clone()) => return,
            Ok(()) = changes.changed() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use axum::http::{StatusCode, header};
    use rift_error::errors;
    use rift_index::WorkspaceIndexLimits;
    use rift_protocol::configuration::ServerConfiguration;
    use rift_protocol::lock::{ProductIdentity, SERVER_PORT_MIN, SERVER_TOKEN_LENGTH, ServerLock};
    use tokio_util::sync::CancellationToken;

    use tokio::time::Instant;

    use crate::failure::{McpErrorExt as _, WireFailure as _};
    use crate::server::EngineHold;
    use crate::server_settings::ServerSettings;
    use crate::validation::{IndexSupervisor, IndexValidation};

    use super::{
        HttpServer, IdleTracker, RequestGate, STATUS_PATH, TokenCheck, authorize_request,
        bearer_authorized, bind_first_free, classify_serve_outcome, mint_token, server_status,
        status_document, stop_outcome_label, unauthorized, watch_idle, watch_idle_under,
    };

    #[tokio::test]
    async fn http_results_carry_server_info_and_keep_their_metadata() {
        use axum::response::IntoResponse as _;
        use serde_json::json;

        let body = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"resultType": "complete", "tools": [], "_meta": {"page": true}}
        });
        let response = (
            [(header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response();
        let response = super::server_result_metadata(response).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("HTTP result body");
        let result: serde_json::Value = serde_json::from_slice(&bytes).expect("HTTP result JSON");
        let mut expected = body;
        expected["result"]["_meta"]["io.modelcontextprotocol/serverInfo"] =
            json!({"name": "rift", "version": env!("CARGO_PKG_VERSION")});
        assert_eq!(result, expected);

        let body = json!({
            "jsonrpc": "2.0", "id": 2,
            "error": {"code": -32602, "message": "invalid params"}
        });
        let response = (
            [(header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response();
        let response = super::server_result_metadata(response).await;
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("HTTP error body");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).expect("HTTP error JSON"),
            body
        );
    }

    #[test]
    fn minted_token_satisfies_the_advertised_lock_contract() {
        let token = mint_token().expect("token must mint");
        assert_eq!(token.len(), SERVER_TOKEN_LENGTH);
        assert!(
            token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
            "token must stay within the base64url alphabet: {token}"
        );
        let lock = ServerLock {
            port: SERVER_PORT_MIN,
            token,
            pid: 1,
            identity: ProductIdentity {
                version: "0.0.9".to_owned(),
            },
            server: rift_protocol::configuration::ServerConfiguration::default(),
            root: None,
            namespace: None,
        };
        assert_eq!(lock.validate(), Ok(()));
    }

    #[test]
    fn two_minted_tokens_differ() {
        let first = mint_token().expect("first token must mint");
        let second = mint_token().expect("second token must mint");
        assert_ne!(first, second, "two mints must draw fresh entropy");
    }

    #[test]
    fn bind_selects_the_first_free_port() {
        let (port, bound) =
            bind_first_free(4..=6, Ok::<u16, std::io::Error>).expect("first port must bind");
        assert_eq!((port, bound), (4, 4));
    }

    #[test]
    fn bind_skips_busy_ports() {
        let (port, bound) = bind_first_free(4..=6, |port| {
            if port < 6 {
                Err(std::io::Error::from(std::io::ErrorKind::AddrInUse))
            } else {
                Ok(port)
            }
        })
        .expect("the free port must bind");
        assert_eq!((port, bound), (6, 6));
    }

    #[test]
    fn boundary_port_is_accepted() {
        let (port, _) = bind_first_free(6..=6, Ok::<u16, std::io::Error>)
            .expect("a single-port range must bind its boundary");
        assert_eq!(port, 6);
    }

    #[test]
    fn a_single_port_in_use_is_named() {
        let refused = |kind: std::io::ErrorKind| {
            bind_first_free(6..=6, |_| Err::<u16, _>(std::io::Error::from(kind)))
                .expect_err("a refused port must refuse the range")
        };
        let error = refused(std::io::ErrorKind::AddrInUse);
        assert_eq!(error.slug(), errors::mcp::http_port_in_use::SLUG);
        assert!(error.to_string().contains("port 6 on 127.0.0.1 is in use"));
        assert_eq!(
            refused(std::io::ErrorKind::PermissionDenied).slug(),
            errors::mcp::http_ports_exhausted::SLUG,
            "a port refused for another reason is not reported as in use"
        );
    }

    #[test]
    fn exhausted_range_names_its_bounds_and_classifies_transient() {
        let error = bind_first_free(4..=6, |_| {
            Err::<u16, _>(std::io::Error::from(std::io::ErrorKind::AddrInUse))
        })
        .expect_err("an all-busy range must refuse");
        assert_eq!(error.slug(), errors::mcp::http_ports_exhausted::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "port_min" && value == "4")
        );
        assert!(
            error
                .context()
                .any(|(key, value)| key == "port_max" && value == "6")
        );
        let wire = error
            .mcp()
            .wire_error(rift_protocol::error::ErrorPhase::Read);
        assert_eq!(
            wire.code,
            rift_protocol::error::ErrorCode::TemporarilyUnavailable
        );
        assert_eq!(
            wire.retry,
            rift_protocol::error::RetryDirective::SameRequest
        );
    }

    #[test]
    fn serve_error_names_its_operation_and_exposes_the_source() {
        let error = errors::mcp::http_serve_failed()
            .operation("http serve loop")
            .source(std::io::Error::other("socket gone"))
            .error();
        assert_eq!(error.slug(), errors::mcp::http_serve_failed::SLUG);
        let rendered = error.to_string();
        assert!(rendered.contains("http serve loop"), "{rendered}");
        let source = std::error::Error::source(&error).expect("source must be exposed");
        assert_eq!(source.to_string(), "socket gone");
    }

    #[test]
    fn ports_exhausted_carries_no_source() {
        let error = bind_first_free(4..=6, |_| {
            Err::<u16, _>(std::io::Error::from(std::io::ErrorKind::AddrInUse))
        })
        .expect_err("an all-busy range must refuse");
        assert!(
            std::error::Error::source(&error).is_none(),
            "an exhausted range has no underlying failure to expose"
        );
    }

    #[test]
    fn clean_serve_outcome_classifies_as_success() {
        assert!(classify_serve_outcome(Ok(Ok(()))).is_ok());
    }

    #[test]
    fn serve_loop_failure_names_the_loop() {
        let error = classify_serve_outcome(Ok(Err(std::io::Error::other("socket gone"))))
            .expect_err("a serve loop failure must classify as an error");
        let rendered = error.to_string();
        assert!(rendered.contains("http serve loop"), "{rendered}");
    }

    #[tokio::test]
    async fn aborted_serve_task_names_the_task() {
        let handle = tokio::spawn(std::future::pending::<Result<(), std::io::Error>>());
        handle.abort();
        let outcome = handle.await;
        let error = classify_serve_outcome(outcome)
            .expect_err("an aborted serving task must classify as an error");
        let rendered = error.to_string();
        assert!(rendered.contains("http serve task"), "{rendered}");
    }

    /// A stop stage passes its outcome through unchanged and records its name, its
    /// outcome, and a failure's error.
    #[test]
    fn a_stop_stage_records_its_name_outcome_and_error() {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("the default filter parses");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the fixture runtime must start");
        let deadline = Instant::now() + Duration::from_secs(4);
        let (passed, failed) = runtime.block_on(async {
            let passed = super::stop_stage("passing stage", deadline, async {
                Ok::<_, rift_error::RiftError>(7)
            })
            .await;
            let failed = super::stop_stage("failing stage", deadline, async {
                errors::mcp::http_serve_failed()
                    .operation("failing stage")
                    .source(std::io::Error::other("injected stage failure"))
                    .fail::<()>()
            })
            .await;
            (passed, failed)
        });
        drop(recorder);

        assert_eq!(passed.ok(), Some(7));
        assert!(failed.is_err(), "the stage failure passes through");
        let ended = drain
            .queued_records()
            .into_iter()
            .filter(|record| record.message() == "stop stage ended")
            .collect::<Vec<_>>();
        assert_eq!(ended.len(), 2, "one record per stage: {ended:?}");
        assert!(ended[0].fields().contains("passing stage"), "{ended:?}");
        assert!(
            ended[0].fields().contains("\"outcome\":\"ok\""),
            "{ended:?}"
        );
        assert_eq!(ended[1].level(), "warn");
        assert!(ended[1].fields().contains("failing stage"), "{ended:?}");
        assert!(
            ended[1].fields().contains("injected stage failure"),
            "{ended:?}"
        );
    }

    /// A metrics close held past the stop's deadline ends its stage with the outcome
    /// `timeout` and no error, so the stop's exit status stays clean, and records the
    /// close at `warn` with the stage it was in.
    #[tokio::test]
    async fn a_metrics_close_past_the_stop_deadline_ends_its_stage_without_an_error()
    -> Result<(), Box<dyn std::error::Error>> {
        const BUDGET: Duration = Duration::from_secs(4);
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let store = rift_tracing::LogStore::open(&directory.path().join("metrics"), None).await?;
        let (holding, release) = store.hold_next_close();
        let deadline = Instant::now() + BUDGET;

        // The held writer answers nothing, so the paused clock reaches the deadline only
        // once the close waits inside its close stage.
        let (closed, held) = tokio::join!(super::close_logs(Some(&store), deadline), async {
            let held = holding.await;
            tokio::time::pause();
            tokio::time::advance(BUDGET).await;
            held
        });

        held?;
        closed?;
        tokio::time::resume();
        release.send(())?;
        drop(recorder);
        let records = drain.queued_records();
        let ended = records
            .iter()
            .find(|record| record.message() == "stop stage ended")
            .ok_or("the stage ended with a record")?;
        assert_eq!(ended.level(), "warn");
        let ended: serde_json::Value = serde_json::from_str(ended.fields())?;
        assert_eq!(ended["stage"], "metrics database close", "{ended}");
        assert_eq!(ended["outcome"], "timeout", "{ended}");
        let close = records
            .iter()
            .find(|record| {
                record.operation() == "database.close"
                    && record.message().starts_with("database close outlasted")
            })
            .ok_or("the close was recorded")?;
        assert_eq!(close.level(), "warn");
        assert_eq!(
            close.message(),
            "database close outlasted the shutdown deadline; the write-ahead log stays for \
             the next open"
        );
        let close: serde_json::Value = serde_json::from_str(close.fields())?;
        assert_eq!(close["database"], "metrics", "{close}");
        assert_eq!(close["stage"], "close", "{close}");
        assert!(close.get("elapsed_ms").is_some(), "{close}");
        Ok(())
    }

    /// Every stop stage records its opening, and the stage the stop deadline expires in
    /// publishes the operations still open, once: a stage that starts past the deadline
    /// publishes nothing.
    #[tokio::test(start_paused = true)]
    async fn the_stage_the_stop_deadline_expires_in_publishes_the_operations_in_flight()
    -> Result<(), Box<dyn std::error::Error>> {
        const BUDGET: Duration = Duration::from_millis(10);
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let deadline = Instant::now() + BUDGET;
        let stages = [
            ("engines shutdown", Duration::ZERO),
            ("index supervisor shutdown", BUDGET * 2),
            ("SQLite worker shutdown", Duration::ZERO),
        ];
        for (stage, spent) in stages {
            super::stop_stage(stage, deadline, async move {
                tokio::time::advance(spent).await;
                Ok::<_, rift_error::RiftError>(())
            })
            .await?;
        }
        drop(recorder);

        let records = drain.queued_records();
        let opened = records
            .iter()
            .filter(|record| record.message() == "operation opened")
            .count();
        assert_eq!(opened, stages.len(), "one opening per stage: {records:?}");
        let tables = records
            .iter()
            .filter(|record| record.message() == "operations in flight")
            .collect::<Vec<_>>();
        assert_eq!(tables.len(), 1, "one publication per stop: {tables:?}");
        assert_eq!(
            tables[0].level(),
            "warn",
            "a WARN filter keeps it: {tables:?}"
        );
        let table: serde_json::Value = serde_json::from_str(tables[0].fields())?;
        assert_eq!(table["reason"], "stop deadline", "{table}");
        assert_eq!(
            table["root_span"]["fields"]["stage"], "index supervisor shutdown",
            "{table}"
        );
        assert!(
            table["operations"]
                .as_str()
                .is_some_and(|listed| listed.contains("\"operation\":\"server.stop\"")),
            "{table}"
        );
        Ok(())
    }

    #[test]
    fn stop_outcome_label_names_both_outcomes() {
        assert_eq!(stop_outcome_label(true), "ok");
        assert_eq!(stop_outcome_label(false), "error");
    }

    #[test]
    fn stopping_retires_index_data_without_waiting_for_its_release() {
        const WAIT_MAX: Duration = Duration::from_secs(2);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .expect("the fixture runtime must start");
        runtime.block_on(async {
            let directory = tempfile::tempdir().expect("the fixture root must be created");
            let (validation, _invalidations) =
                IndexValidation::new(WorkspaceIndexLimits::default().files_max());
            let retired = Arc::downgrade(&validation);
            let server = HttpServer {
                port: SERVER_PORT_MIN,
                token: mint_token().expect("token must mint"),
                identity: ProductIdentity {
                    version: "0.0.9".to_owned(),
                },
                settings: crate::server_settings::ServerSettings::default(),
                stop: CancellationToken::new(),
                serving: tokio::spawn(std::future::ready(Ok::<(), std::io::Error>(()))),
                idle_watch: tokio::spawn(std::future::ready(())),
                repository_idle_watch: None,
                supervisor: Some(IndexSupervisor { validation }),
                engines: Some(Arc::new(EngineHold::new(
                    directory.path().to_path_buf(),
                    BTreeMap::new(),
                    BTreeMap::new(),
                ))),
                search_index: None,
                logs: None,
                repository_workspaces: None,
                restart: crate::ServerRestart::default(),
            };
            let (occupied, ready) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::sync_channel(1);
            let blocking = tokio::task::spawn_blocking(move || {
                occupied
                    .send(())
                    .expect("the fixture must observe the worker");
                // A failed assertion cannot leave Runtime::drop waiting on this worker.
                let _released = released.recv_timeout(WAIT_MAX);
            });
            ready.await.expect("the blocking worker must start");

            let result = tokio::time::timeout(WAIT_MAX, server.stopped(WAIT_MAX)).await;
            let retained_while_queued = retired.upgrade().is_some();
            let _released = release.send(());
            let (_deadline, stopped) = result.expect("stopping must not wait for index release");
            stopped.expect("the serving tasks must stop successfully");
            assert!(
                retained_while_queued,
                "retired index data must wait on the blocking pool, outside the stop"
            );
            blocking.await.expect("the occupied worker must finish");
            tokio::time::timeout(WAIT_MAX, async {
                while retired.upgrade().is_some() {
                    tokio::task::yield_now().await;
                }
                // A zero strong count can precede Drop's return. The sole blocking
                // worker cannot run this marker until that earlier Drop completes.
                tokio::task::spawn_blocking(|| ())
                    .await
                    .expect("index release must leave the blocking worker usable");
            })
            .await
            .expect("an embedded runtime must eventually release the retired index");
        });
    }

    #[tokio::test(start_paused = true)]
    async fn the_stop_budget_starts_where_a_serve_loop_ended_on_its_own() {
        /// How long the server serves before its loop ends. It outlasts the
        /// budget, so a deadline taken where serving began is already spent.
        const SERVE_SPAN: Duration = Duration::from_secs(30);
        /// The budget every stage of the stop shares.
        const STOP_BUDGET: Duration = Duration::from_secs(8);

        let directory = tempfile::tempdir().expect("the fixture root must be created");
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        *validation.task.lock().await = Some(tokio::spawn(std::future::pending::<()>()));
        let server = HttpServer {
            port: SERVER_PORT_MIN,
            token: mint_token().expect("token must mint"),
            identity: ProductIdentity {
                version: "0.0.9".to_owned(),
            },
            settings: crate::server_settings::ServerSettings::default(),
            stop: CancellationToken::new(),
            serving: tokio::spawn(async {
                tokio::time::sleep(SERVE_SPAN).await;
                Ok::<(), std::io::Error>(())
            }),
            idle_watch: tokio::spawn(std::future::ready(())),
            repository_idle_watch: None,
            supervisor: Some(IndexSupervisor { validation }),
            engines: Some(Arc::new(EngineHold::new(
                directory.path().to_path_buf(),
                BTreeMap::new(),
                BTreeMap::new(),
            ))),
            search_index: None,
            logs: None,
            repository_workspaces: None,
            restart: crate::ServerRestart::default(),
        };

        let started = Instant::now();
        let (deadline, stopped) = server.stopped(STOP_BUDGET).await;
        let served_until = started + SERVE_SPAN;
        assert_eq!(
            deadline,
            served_until + STOP_BUDGET,
            "a serve loop that ended on its own begins the stop: \
             served_until={served_until:?}, budget={STOP_BUDGET:?}, deadline={deadline:?}"
        );
        assert_eq!(
            Instant::now(),
            deadline,
            "the later stages must be given the whole budget"
        );
        stopped.expect("a supervisor aborted at the deadline ends its stage `timeout`, no error");
    }

    /// A supervisor that never joins is aborted `reserve` before the stop's deadline: its
    /// stage ends `timeout` at `warn` with nothing of the stages' bound left, publishes the
    /// operations in flight, and fails nothing, while the returned deadline keeps the
    /// whole budget for the caller's database close and log flush.
    #[tokio::test(start_paused = true)]
    async fn a_supervisor_that_never_joins_ends_its_stage_by_the_reserve()
    -> Result<(), Box<dyn std::error::Error>> {
        const STOP_BUDGET: Duration = Duration::from_secs(4);
        const RESERVE: Duration = Duration::from_secs(1);
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        *validation.task.lock().await = Some(tokio::spawn(std::future::pending::<()>()));
        let stop = CancellationToken::new();
        let server = HttpServer {
            port: SERVER_PORT_MIN,
            token: mint_token()?,
            identity: ProductIdentity {
                version: "0.0.9".to_owned(),
            },
            settings: crate::server_settings::ServerSettings::default(),
            stop: stop.clone(),
            serving: tokio::spawn(std::future::ready(Ok::<(), std::io::Error>(()))),
            idle_watch: tokio::spawn(std::future::ready(())),
            repository_idle_watch: None,
            supervisor: Some(IndexSupervisor { validation }),
            engines: Some(Arc::new(EngineHold::new(
                directory.path().to_path_buf(),
                BTreeMap::new(),
                BTreeMap::new(),
            ))),
            search_index: None,
            logs: None,
            repository_workspaces: None,
            restart: crate::ServerRestart::default(),
        };

        let started = Instant::now();
        stop.cancel();
        let (deadline, stopped, _database) =
            server.stopped_before_database(STOP_BUDGET, RESERVE).await;
        drop(recorder);

        stopped?;
        assert_eq!(
            deadline,
            started + STOP_BUDGET,
            "the deadline keeps the budget"
        );
        assert_eq!(
            Instant::now(),
            deadline - RESERVE,
            "the stages end by the reserve before the deadline"
        );
        let records = drain.queued_records();
        let ended = records
            .iter()
            .filter(|record| record.message() == "stop stage ended")
            .map(|record| Ok((record.level(), serde_json::from_str(record.fields())?)))
            .collect::<Result<Vec<(_, serde_json::Value)>, serde_json::Error>>()?;
        let (level, supervisor) = ended
            .iter()
            .find(|(_, fields)| fields["stage"] == "index supervisor shutdown")
            .ok_or("the supervisor stage ended with a record")?;
        assert_eq!(*level, "warn", "{supervisor}");
        assert_eq!(supervisor["outcome"], "timeout", "{supervisor}");
        let tables = records
            .iter()
            .filter(|record| record.message() == "operations in flight")
            .map(|record| serde_json::from_str::<serde_json::Value>(record.fields()))
            .collect::<Result<Vec<_>, _>>()?;
        assert!(
            tables.iter().any(|table| table["reason"] == "stop deadline"
                && table["root_span"]["fields"]["stage"] == "index supervisor shutdown"),
            "{tables:?}"
        );
        let stopped_line = records
            .iter()
            .find(|record| record.message() == "MCP server stopped")
            .ok_or("the stop records its end")?;
        assert!(
            stopped_line.fields().contains("\"outcome\":\"ok\""),
            "{}",
            stopped_line.fields()
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_serve_loop_a_client_holds_is_cancelled_without_failing_the_stop() {
        /// The budget every stage of the stop shares.
        const STOP_BUDGET: Duration = Duration::from_secs(8);

        /// Records that the serve loop holding it was dropped.
        struct Held(Arc<AtomicBool>);

        impl Drop for Held {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let directory = tempfile::tempdir().expect("the fixture root must be created");
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let stop = CancellationToken::new();
        let cancelled = Arc::new(AtomicBool::new(false));
        let held = Held(Arc::clone(&cancelled));
        let server = HttpServer {
            port: SERVER_PORT_MIN,
            token: mint_token().expect("token must mint"),
            identity: ProductIdentity {
                version: "0.0.9".to_owned(),
            },
            settings: crate::server_settings::ServerSettings::default(),
            stop: stop.clone(),
            // A serve loop a connected client never lets finish.
            serving: tokio::spawn(async move {
                let _held = held;
                std::future::pending::<Result<(), std::io::Error>>().await
            }),
            idle_watch: tokio::spawn(std::future::ready(())),
            repository_idle_watch: None,
            supervisor: Some(IndexSupervisor { validation }),
            engines: Some(Arc::new(EngineHold::new(
                directory.path().to_path_buf(),
                BTreeMap::new(),
                BTreeMap::new(),
            ))),
            search_index: None,
            logs: None,
            repository_workspaces: None,
            restart: crate::ServerRestart::default(),
        };

        let started = Instant::now();
        stop.cancel();
        let (deadline, stopped) = server.stopped(STOP_BUDGET).await;
        assert_eq!(deadline, started + STOP_BUDGET);
        assert!(
            Instant::now() < deadline,
            "the stop must not wait on the client: now={:?}, deadline={deadline:?}",
            Instant::now()
        );
        stopped.expect("a client holding the serve loop must not fail the stop");
        tokio::task::yield_now().await;
        assert!(
            cancelled.load(Ordering::SeqCst),
            "the stop cancels the serve loop"
        );
    }

    #[test]
    fn poisoned_activity_lock_still_tracks_activity() {
        let idle = Arc::new(IdleTracker::new());
        let poisoner = Arc::clone(&idle);
        std::thread::spawn(move || {
            let _guard = poisoner
                .state
                .lock()
                .expect("the first lock of a fresh tracker must succeed");
            panic!("poison the activity lock");
        })
        .join()
        .expect_err("the poisoning thread must end by panic");
        assert!(
            idle.state.lock().is_err(),
            "the lock must be poisoned for the recovery arm to matter"
        );
        let before = Instant::now();
        drop(idle.begin());
        let deadline = idle
            .idle_deadline(Duration::from_secs(5))
            .expect("completed activity must have an idle deadline");
        assert!(
            deadline >= before + Duration::from_secs(5),
            "a recovered tracker must keep tracking completed activity"
        );
    }

    #[test]
    fn exact_bearer_token_is_authorized() {
        assert!(bearer_authorized(Some("Bearer secret"), "secret"));
    }

    #[test]
    fn wrong_token_is_refused() {
        assert!(!bearer_authorized(Some("Bearer secrex"), "secret"));
        assert!(!bearer_authorized(Some("Bearer secre"), "secret"));
        assert!(!bearer_authorized(Some("Bearer secrets"), "secret"));
    }

    #[test]
    fn malformed_authorization_is_refused() {
        for value in [
            "secret",
            "bearer secret",
            "Bearer",
            "Bearer  secret",
            "Basic secret",
            "",
        ] {
            assert!(
                !bearer_authorized(Some(value), "secret"),
                "malformed value must be refused: {value:?}"
            );
        }
    }

    #[test]
    fn missing_authorization_is_refused() {
        assert!(!bearer_authorized(None, "secret"));
    }

    #[test]
    fn the_required_check_is_the_default_and_the_bearer_gate() {
        assert_eq!(TokenCheck::default(), TokenCheck::Required);
        assert!(TokenCheck::Required.accepts(Some("Bearer secret"), "secret"));
        assert!(!TokenCheck::Required.accepts(Some("Bearer wrong!"), "secret"));
        assert!(!TokenCheck::Required.accepts(None, "secret"));
    }

    #[test]
    fn a_skipped_check_accepts_what_the_request_presents() {
        assert!(TokenCheck::Skipped.accepts(None, "secret"));
        assert!(TokenCheck::Skipped.accepts(Some("Bearer wrong!"), "secret"));
        assert!(TokenCheck::Skipped.accepts(Some("Basic secret"), "secret"));
    }

    #[test]
    fn refusal_carries_the_authenticate_scheme() {
        let response = unauthorized();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response
                .headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer")
        );
    }

    #[test]
    fn loopback_hosts_are_accepted_with_and_without_ports() {
        for host in [
            "127.0.0.1",
            "127.0.0.1:12345",
            "localhost",
            "localhost:80",
            "LOCALHOST:13000",
            "[::1]",
            "[::1]:12000",
        ] {
            assert!(
                super::host_is_loopback(host),
                "host {host:?} must be accepted"
            );
        }
    }

    #[test]
    fn foreign_hosts_are_refused() {
        for host in [
            "",
            "rift.example",
            "rift.example:12345",
            "127.0.0.1.rift.example",
            "localhost:port",
            "[::2]:80",
            "127.0.0.1:",
        ] {
            assert!(
                !super::host_is_loopback(host),
                "host {host:?} must be refused"
            );
        }
    }

    #[test]
    fn loopback_origins_are_accepted() {
        for origin in [
            "http://127.0.0.1:5500",
            "https://localhost",
            "HTTP://[::1]:13000",
        ] {
            assert!(
                super::origin_is_loopback(origin),
                "origin {origin:?} must be accepted"
            );
        }
    }

    #[test]
    fn foreign_origins_are_refused() {
        for origin in [
            "",
            "null",
            "http://rift.example",
            "https://rift.example:443",
            "file://127.0.0.1",
            "127.0.0.1",
        ] {
            assert!(
                !super::origin_is_loopback(origin),
                "origin {origin:?} must be refused"
            );
        }
    }

    #[test]
    fn boundary_refusal_names_the_header() {
        let response = super::boundary_refusal("Origin");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_watch_stops_a_quiet_server() {
        let idle = Arc::new(IdleTracker::new());
        let stop = CancellationToken::new();
        let watch = tokio::spawn(watch_idle(
            Arc::clone(&idle),
            Duration::from_secs(5),
            stop.clone(),
        ));
        tokio::time::sleep(Duration::from_secs(6)).await;
        watch.await.expect("watch task must join");
        assert!(
            stop.is_cancelled(),
            "a quiet span past the timeout must stop the server"
        );
    }

    /// A server whose start takes longer than its idle timeout serves for the whole timeout,
    /// and a timeout it takes over meanwhile counts from the same instant.
    #[tokio::test(start_paused = true)]
    async fn the_time_a_server_takes_to_start_is_no_idle_time() {
        let idle_after = |seconds: u64| ServerConfiguration {
            timeouts: rift_protocol::configuration::ServerTimeouts {
                idle: rift_protocol::configuration::Duration::from_millis(seconds * 1_000),
                ..rift_protocol::configuration::ServerTimeouts::default()
            },
            ..ServerConfiguration::default()
        };
        let idle = Arc::new(IdleTracker::new());
        tokio::time::sleep(Duration::from_secs(20)).await;

        let settings = ServerSettings::new(idle_after(5));
        let stop = CancellationToken::new();
        let serving = Instant::now();
        let watch = tokio::spawn(watch_idle_under(idle, settings.clone(), stop.clone()));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            !stop.is_cancelled(),
            "the server serves although its start took longer than the idle timeout"
        );
        assert!(settings.take_over(&idle_after(6)));
        watch.await.expect("watch task must join");
        assert!(stop.is_cancelled());
        let served = serving.elapsed();
        assert!(
            (Duration::from_secs(6)..Duration::from_secs(7)).contains(&served),
            "the server stops 6 s after it began to serve, not after {served:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn completed_activity_defers_the_idle_stop() {
        let idle = Arc::new(IdleTracker::new());
        let stop = CancellationToken::new();
        let watch = tokio::spawn(watch_idle(
            Arc::clone(&idle),
            Duration::from_secs(5),
            stop.clone(),
        ));
        tokio::time::sleep(Duration::from_secs(3)).await;
        drop(idle.begin());
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            !stop.is_cancelled(),
            "completed activity inside the span must defer the stop"
        );
        tokio::time::sleep(Duration::from_secs(3)).await;
        watch.await.expect("watch task must join");
        assert!(
            stop.is_cancelled(),
            "the deferred deadline must still stop the server"
        );
    }

    /// A background job holds the server from going idle but not a worktree from going
    /// unread: its running and its end leave the unread deadline to the requests.
    #[tokio::test(start_paused = true)]
    async fn a_background_job_holds_the_server_but_not_the_unread_deadline() {
        let idle = IdleTracker::new();
        let timeout = Duration::from_secs(5);
        let unread = idle.unread_deadline(timeout);
        let job = idle.begin_background();
        assert_eq!(idle.idle_deadline(timeout), None);
        assert_eq!(idle.unread_deadline(timeout), unread);
        assert!(!idle.settled(Duration::from_millis(10)).await);
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(
            idle.unread_deadline(timeout)
                .is_some_and(|d| d <= Instant::now())
        );
        drop(job);
        assert_eq!(idle.idle_deadline(timeout), unread);
        let request = idle.begin();
        assert_eq!(idle.unread_deadline(timeout), None);
        drop(request);
    }

    #[tokio::test(start_paused = true)]
    async fn a_status_request_leaves_the_idle_deadline_where_it_was() {
        use tower_service::Service as _;
        let idle = Arc::new(IdleTracker::new());
        let gate = RequestGate {
            token: Arc::from("token"),
            check: TokenCheck::Skipped,
            idle: Arc::clone(&idle),
        };
        let status_idle = Arc::clone(&idle);
        let mut router = axum::Router::new()
            .route(
                STATUS_PATH,
                axum::routing::get(move || {
                    std::future::ready(status_document(&server_status(
                        &status_idle,
                        rift_protocol::configuration::SERVER_MEMORY_DEFAULT,
                    )))
                }),
            )
            .route(
                "/work",
                axum::routing::get(|| std::future::ready(StatusCode::OK)),
            )
            .layer(axum::middleware::from_fn_with_state(
                gate,
                authorize_request,
            ));
        let before = idle.idle_deadline(Duration::from_secs(5));
        tokio::time::sleep(Duration::from_secs(3)).await;
        let request = |path: &str| {
            axum::http::Request::get(path)
                .body(axum::body::Body::empty())
                .expect("request")
        };
        let answer = router.call(request(STATUS_PATH)).await.expect("status");
        assert_eq!(answer.status(), StatusCode::OK);
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .expect("body");
        let status: rift_protocol::lock::ServerStatus =
            serde_json::from_slice(&body).expect("status document");
        assert_eq!(
            status.tasks.running, 0,
            "a status request never counts itself"
        );
        assert_eq!(idle.idle_deadline(Duration::from_secs(5)), before);
        let answer = router.call(request("/work")).await.expect("work");
        assert_eq!(answer.status(), StatusCode::OK);
        assert!(
            idle.idle_deadline(Duration::from_secs(5)) > before,
            "any other request moves the deadline"
        );
    }

    #[tokio::test]
    async fn status_refuses_a_document_that_exceeds_its_byte_bound() {
        let status = rift_protocol::lock::ServerStatus {
            index: Some(rift_protocol::lock::ServerIndexStatus {
                indexing: true,
                prepared: Some(u64::MAX),
                total: Some(u64::MAX),
                step: Some(rift_protocol::lock::IndexSyncStep::DocumentationWritten),
                phase: Some(rift_protocol::lock::IndexPhase::Publishing),
                files_per_second: Some(u64::MAX),
                remaining_seconds: Some(u64::MAX),
                symbols: Some(u64::MAX),
                edges: Some(u64::MAX),
            }),
            tasks: rift_protocol::lock::ServerTasks {
                running: u64::MAX,
                idle: u64::MAX,
            },
            memory_bytes: Some(u64::MAX),
            memory_limit_bytes: u64::MAX,
            held_workspaces: Some(u64::MAX),
        };
        let mut bytes = serde_json::to_vec(&status).expect("status");
        assert!(bytes.len() < super::STATUS_RESPONSE_BYTES_MAX);
        bytes.resize(super::STATUS_RESPONSE_BYTES_MAX + 1, b' ');
        assert_eq!(
            serde_json::from_slice::<rift_protocol::lock::ServerStatus>(&bytes).expect("padding"),
            status
        );

        for send_length in [true, false] {
            let body = bytes.clone();
            let router = axum::Router::new().route(
                STATUS_PATH,
                axum::routing::get(move || {
                    let reply = if send_length {
                        axum::body::Body::from(body)
                    } else {
                        let chunks = body
                            .chunks(128)
                            .map(|part| Ok::<_, std::io::Error>(part.to_vec()))
                            .collect::<Vec<_>>();
                        axum::body::Body::from_stream(futures_util::stream::iter(chunks))
                    };
                    std::future::ready(reply)
                }),
            );
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("listener");
            let port = listener.local_addr().expect("address").port();
            let serving = tokio::spawn(async { axum::serve(listener, router).await });
            let lock = ServerLock {
                port,
                token: "a".repeat(SERVER_TOKEN_LENGTH),
                pid: std::process::id(),
                identity: ProductIdentity {
                    version: "0.0.109".to_owned(),
                },
                server: rift_protocol::configuration::ServerConfiguration::default(),
                root: None,
                namespace: None,
            };
            assert_eq!(
                super::request_status(&lock, std::path::Path::new(".")).await,
                None
            );
            serving.abort();
            assert!(serving.await.expect_err("serve aborted").is_cancelled());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn authorized_request_defers_idle_stop_until_after_completion() {
        let idle = Arc::new(IdleTracker::new());
        let stop = CancellationToken::new();
        let watch = tokio::spawn(watch_idle(
            Arc::clone(&idle),
            Duration::from_secs(5),
            stop.clone(),
        ));
        let request = idle.begin();
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(
            !stop.is_cancelled(),
            "idle timeout must not stop an authorized request in progress"
        );
        drop(request);
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(
            !stop.is_cancelled(),
            "idle time starts after the last authorized request completes"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        watch.await.expect("watch task must join");
        assert!(
            stop.is_cancelled(),
            "the later quiet span must stop the server"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn every_active_request_must_complete_before_idle_time_starts() {
        let idle = Arc::new(IdleTracker::new());
        let stop = CancellationToken::new();
        let watch = tokio::spawn(watch_idle(
            Arc::clone(&idle),
            Duration::from_secs(5),
            stop.clone(),
        ));
        let first = idle.begin();
        let second = idle.begin();
        drop(first);
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(
            !stop.is_cancelled(),
            "one remaining authorized request must keep the server active"
        );
        drop(second);
        tokio::time::sleep(Duration::from_secs(6)).await;
        watch.await.expect("watch task must join");
        assert!(
            stop.is_cancelled(),
            "idle time starts after final completion"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn external_cancel_ends_the_idle_watch() {
        let idle = Arc::new(IdleTracker::new());
        let stop = CancellationToken::new();
        let watch = tokio::spawn(watch_idle(
            Arc::clone(&idle),
            Duration::from_hours(1),
            stop.clone(),
        ));
        stop.cancel();
        watch
            .await
            .expect("an externally cancelled watch must end promptly");
    }

    /// A metrics close queued behind a held writer at the stop's deadline ends its stage
    /// with the outcome `timeout` and no error, so the stop's exit status stays clean. A
    /// test connection holds the write lock while an append is queued ahead of the close,
    /// so the writer thread cannot answer the close before the lock is released, and the
    /// paused clock carries the deadline past while the writer waits. The writer's busy
    /// timeout, `METRICS_BUSY_TIMEOUT_MS`, only bounds that wait; the append that commits
    /// after the release proves the lock outlasted the deadline.
    #[tokio::test(start_paused = true)]
    async fn a_metrics_close_queued_at_the_stop_deadline_ends_its_stage_without_an_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::task::{Context, Waker};

        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("metrics");
        let store = rift_tracing::LogStore::open(&path, None).await?;
        let holder = rusqlite::Connection::open(&path)?;
        holder.execute_batch("BEGIN IMMEDIATE")?;
        let held = rift_tracing::LogRecord::new(0, "info", "rift", "storage", "test", "held", "{}");
        let records = [held];
        let mut append = Box::pin(store.append(records, 1_000));
        let first_poll =
            std::future::Future::poll(append.as_mut(), &mut Context::from_waker(Waker::noop()));
        assert!(
            first_poll.is_pending(),
            "the held lock keeps the append waiting"
        );

        let deadline = Instant::now() + Duration::from_secs(1);
        super::close_logs(Some(&store), deadline).await?;

        holder.execute_batch("ROLLBACK")?;
        append.await?;
        drop(recorder);
        let records = drain.queued_records();
        let ended = records
            .iter()
            .find(|record| record.message() == "stop stage ended")
            .ok_or("the stage ended with a record")?;
        assert_eq!(ended.level(), "warn");
        let ended: serde_json::Value = serde_json::from_str(ended.fields())?;
        assert_eq!(ended["stage"], "metrics database close", "{ended}");
        assert_eq!(ended["outcome"], "timeout", "{ended}");
        let close = records
            .iter()
            .find(|record| {
                record.operation() == "database.close"
                    && record.message().starts_with("database close outlasted")
            })
            .ok_or("the close was recorded")?;
        assert_eq!(close.level(), "warn");
        let close: serde_json::Value = serde_json::from_str(close.fields())?;
        assert_eq!(close["database"], "metrics", "{close}");
        assert_eq!(close["stage"], "queued", "{close}");
        Ok(())
    }

    /// A server whose serve loop already ended, with no supervisor, no databases, and the
    /// given idle watches and engine hold.
    fn server_with_watches(
        idle_watch: tokio::task::JoinHandle<()>,
        repository_idle_watch: Option<tokio::task::JoinHandle<()>>,
        engines: Option<Arc<EngineHold>>,
    ) -> HttpServer {
        HttpServer {
            port: SERVER_PORT_MIN,
            token: "a".repeat(SERVER_TOKEN_LENGTH),
            identity: ProductIdentity {
                version: "0.0.9".to_owned(),
            },
            settings: crate::server_settings::ServerSettings::default(),
            stop: CancellationToken::new(),
            serving: tokio::spawn(std::future::ready(Ok::<(), std::io::Error>(()))),
            idle_watch,
            repository_idle_watch,
            supervisor: None,
            engines,
            search_index: None,
            logs: None,
            repository_workspaces: None,
            restart: crate::ServerRestart::default(),
        }
    }

    /// An idle watch task that panicked fails the stop under its own stage.
    #[tokio::test]
    async fn an_idle_watch_that_panicked_fails_the_stop() {
        let idle_watch = tokio::spawn(async { panic!("the idle watch panicked") });
        let server = server_with_watches(idle_watch, None, None);

        let (_deadline, stopped) = server.stopped(Duration::from_secs(8)).await;

        let error = stopped.expect_err("a panicked idle watch must fail the stop");
        assert_eq!(error.slug(), errors::mcp::http_serve_failed::SLUG);
        let rendered = error.to_string();
        assert!(rendered.contains("idle watch task"), "{rendered}");
    }

    /// A repository idle watch task that panicked fails the stop under its own stage.
    #[tokio::test]
    async fn a_workspace_idle_watch_that_panicked_fails_the_stop() {
        let repository_idle_watch =
            tokio::spawn(async { panic!("the workspace idle watch panicked") });
        let idle_watch = tokio::spawn(std::future::ready(()));
        let server = server_with_watches(idle_watch, Some(repository_idle_watch), None);

        let (_deadline, stopped) = server.stopped(Duration::from_secs(8)).await;

        let error = stopped.expect_err("a panicked workspace idle watch must fail the stop");
        assert_eq!(error.slug(), errors::mcp::http_serve_failed::SLUG);
        let rendered = error.to_string();
        assert!(rendered.contains("workspace idle watch task"), "{rendered}");
    }

    /// A repository idle watch still running at the stop deadline is aborted, and the
    /// stop fails under the watch's stage exactly at the deadline.
    #[tokio::test(start_paused = true)]
    async fn a_workspace_idle_watch_that_outlasts_the_deadline_is_aborted_and_fails_the_stop() {
        const STOP_BUDGET: Duration = Duration::from_secs(8);
        let repository_idle_watch = tokio::spawn(std::future::pending::<()>());
        let watch = repository_idle_watch.abort_handle();
        let idle_watch = tokio::spawn(std::future::ready(()));
        let server = server_with_watches(idle_watch, Some(repository_idle_watch), None);

        let (deadline, stopped) = server.stopped(STOP_BUDGET).await;

        assert_eq!(
            Instant::now(),
            deadline,
            "the watch is given the whole budget"
        );
        let error = stopped.expect_err("a watch that never ends must fail the stop");
        assert_eq!(error.slug(), errors::mcp::http_serve_failed::SLUG);
        let rendered = error.to_string();
        assert!(rendered.contains("workspace idle watch task"), "{rendered}");
        assert!(
            watch.is_finished(),
            "the stop aborts the watch it gave up on"
        );
    }

    /// An engine hold whose shutdown is still running when the stop deadline passes ends
    /// the engines stage as an error. The idle watch spends the whole budget, and the
    /// hold's one engine slot ends on a task the stop's first poll has not run yet, so the
    /// stage starts at the deadline with its shutdown pending on every run.
    #[tokio::test(start_paused = true)]
    async fn an_engines_shutdown_the_deadline_ends_records_its_stage_failed()
    -> Result<(), Box<dyn std::error::Error>> {
        const STOP_BUDGET: Duration = Duration::from_secs(8);
        let directory = tempfile::tempdir()?;
        let key = rift_server::LspProcessKey::named("ty");
        let configuration = serde_json::from_value(serde_json::json!({ "command": "uvx" }))?;
        let engines = EngineHold::new(
            directory.path().to_path_buf(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("python".to_owned(), key)]),
        );
        let idle_watch = tokio::spawn(tokio::time::sleep(STOP_BUDGET));
        let server = server_with_watches(idle_watch, None, Some(Arc::new(engines)));
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        let (_deadline, stopped) = server.stopped(STOP_BUDGET).await;
        drop(recorder);

        stopped?;
        let records = drain.queued_records();
        let engines_stage = records
            .iter()
            .find(|record| {
                record.message() == "stop stage ended"
                    && record.fields().contains("\"stage\":\"engines shutdown\"")
            })
            .ok_or("the engines stage records how it ended")?;
        let fields: serde_json::Value = serde_json::from_str(engines_stage.fields())?;
        assert_eq!(fields["outcome"], "error", "{fields}");
        let stopped_record = records
            .iter()
            .find(|record| record.message() == "MCP server stopped")
            .ok_or("the stop records its outcome")?;
        let fields: serde_json::Value = serde_json::from_str(stopped_record.fields())?;
        assert_eq!(fields["outcome"], "error", "{fields}");
        Ok(())
    }

    /// A stop failure of the index database lands in the metrics database: another
    /// connection holds the write lock on `.rift/index` while a lexical write waits on it
    /// past the index close, so the worker's stop outlasts its deadline, and the drain's
    /// final flush writes its `database.close` records to `.rift/metrics`.
    ///
    /// The close starts only once the lexical write holds the write turn: its
    /// `lexical.write_turn` span has ended, so its transaction start is waiting on the
    /// held lock, and the worker cannot stop before that lock is released.
    #[tokio::test]
    async fn an_index_close_behind_a_held_write_lock_is_recorded_in_the_metrics_database()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_index::{
            DatabaseName, DatabasePool, LexicalIndexLimits, LexicalSearchIndex, WorkspaceDatabase,
        };

        /// Failure bound on one wait in this case; never a way to order two events.
        const STEP_MAX: Duration = Duration::from_secs(10);
        let directory = tempfile::tempdir()?;
        let state_directory = directory.path().join(".rift");
        std::fs::create_dir_all(&state_directory)?;
        let metrics_path = state_directory.join("metrics");
        let store = Arc::new(rift_tracing::LogStore::open(&metrics_path, None).await?);
        let (recorder, drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let running = rift_tracing::RunningLogDrain::spawn(drain, Arc::clone(&store), 1_000);
        let index_path = DatabaseName::Index.path(&state_directory);
        let database = WorkspaceDatabase::open(
            &index_path,
            DatabaseName::Index,
            DatabasePool::new(4, 30_000),
        )
        .await?;
        let holder = rusqlite::Connection::open(&index_path)?;
        holder.execute_batch("BEGIN IMMEDIATE")?;
        let lexical =
            LexicalSearchIndex::attached(Arc::clone(&database), LexicalIndexLimits::default());
        let writing = tokio::spawn(async move { lexical.replace_all(&[], "held").await });
        tokio::time::timeout(STEP_MAX, async {
            while recorder
                .metrics()
                .find(
                    "traces.span.metrics.calls",
                    &[
                        ("span.name", "lexical.write_turn"),
                        ("span.kind", "Internal"),
                        ("status.code", "Ok"),
                    ],
                )
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_elapsed| "the lexical write never took the write turn")?;
        let search =
            rift_search::SearchIndex::attached(database, rift_index::LexicalIndexLimits::default());
        let mut shutdown =
            super::DeferredDatabaseShutdown(Some(Arc::new(search)), None, Vec::new(), Vec::new());

        shutdown
            .close_search(Instant::now() + Duration::from_millis(200))
            .await?;
        let unwritten = running.stop(Instant::now() + STEP_MAX).await;
        drop(recorder);
        holder.execute_batch("ROLLBACK")?;
        let _refused = tokio::time::timeout(STEP_MAX, writing).await??;
        store.close(Instant::now() + STEP_MAX).await?;

        assert_eq!(unwritten, None, "the final flush writes every record");
        let stored = rift_tracing::LogReader::new(&metrics_path)
            .connect()?
            .recent(&rift_tracing::LogQuery::newest(1_000))?;
        let closes = stored
            .iter()
            .map(rift_tracing::StoredLogRecord::record)
            .filter(|record| record.operation() == "database.close")
            .map(|record| {
                let fields: serde_json::Value = serde_json::from_str(record.fields())?;
                Ok((
                    record.level().to_owned(),
                    record.message().to_owned(),
                    fields,
                ))
            })
            .collect::<Result<Vec<_>, serde_json::Error>>()?;
        let outlasted = closes
            .iter()
            .find(|(_, message, _)| {
                message.starts_with("SQLite worker outlasted the shutdown deadline")
            })
            .ok_or_else(|| format!("the metrics database holds the index close: {closes:?}"))?;
        assert_eq!(outlasted.0, "warn");
        assert_eq!(outlasted.2["database"], "index", "{:?}", outlasted.2);
        Ok(())
    }
}
