pub(crate) mod candidates;
pub(crate) mod maintenance;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rayon::{ThreadPool, ThreadPoolBuilder};
use rift_core::SourceVisibility;
use rift_error::{RiftError, errors};
use rift_index::{
    ChangeSet, LastCapture, LexicalIndexLimits, PathChange, PathChanges, TreeCapture,
    WorkspaceIndexLimits, is_connection_unavailable,
};
use rift_protocol::configuration::{
    LspConfiguration, SEARCH_BUSY_TIMEOUT_MS_MAX, SEARCH_POOL_SLOTS_MAX, SERVER_NUM_WORKERS_MAX,
    SearchConfiguration, ServerConfiguration,
};
use rift_protocol::error as wire;
use rift_protocol::lock::ProductIdentity;
use rift_protocol::map::LspState;
use rift_protocol::mcp_facets::SymbolFacets;
use rift_protocol::read::{
    FacetsParams, ReadWarning, SearchParams, SearchResult, SearchScope, SymbolLookupResult,
    TraversalDirection, TreeRevision,
};
use rift_protocol::revision::Revision;
use rift_ranking::{
    BodyTerms, FileRowFrequencies, ParsedQuery, QueryPhase, RankingInput, RankingWeights,
};
use rift_search::{RevisionScoped, SearchIndex, StoreRanking};
use rift_server::{
    CalleeRoots, EnginePool, EngineReferences, LspProcessKey, PatternBounds, ReadService,
    StoreAnswer, resolve_engine_references, uses_engine_references,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::{IntoCallToolResult, ToolCallContext};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, Implementation, ListResourceTemplatesResult,
    ListResourcesResult, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use tokio::sync::{RwLock, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::failure::{McpErrorExt as _, McpErrorFailExt as _, WireFailure as _};
use crate::global::{
    GlobalRoute, GlobalState, ReadContext, callee_declarations, merge_patterns, merge_search,
    package_patterns, package_search,
};
use crate::history::{AnalysisGate, HistoryLane};
use crate::http::IdleTracker;
use crate::identity::BuildCheckout;
use crate::metrics::{
    Ending, INITIALIZE, MCP_SERVER_OPERATION_DURATION, McpRequest, PING, RESOURCE_TEMPLATES_LIST,
    RESOURCES_LIST, RESOURCES_READ, SCOPE, SKILLS_GET, SKILLS_LIST, TOOLS_CALL, TOOLS_LIST,
};
use crate::output::{Json, ToolFailure};
use crate::parameters::{ParameterFailure, Parameters, SymbolExamples};
use crate::resource;
use crate::storage::WorkspaceStorage;
use crate::validation::{
    ConfigurationFingerprint, ConfigurationState, INDEX_CAPTURE_ATTEMPTS_MAX, IndexState,
    IndexSupervisor, IndexSupervisorContext, IndexValidation, LexicalCommitReport,
    LexicalCommitState, LexicalLane, LexicalWrite, PopulationLane, PublishedWorkspace,
    WatchWorkspace, capture_prepared_workspace, configuration_fingerprint, read_published,
    run_index_supervisor, workspace_watcher,
};

/// The lock a blocking operation's worker permit is recorded under, waits and holds alike.
pub(crate) const WORKER_PERMIT_LOCK: &str = "worker.permit";

/// One admitted blocking operation's worker permit, recorded as [`WORKER_PERMIT_LOCK`].
type WorkerPermit = rift_tracing::Held<tokio::sync::OwnedSemaphorePermit>;

/// Why a worker permit wait ended without the permit: the semaphore closed, which records
/// the wait `refused`, or the queue timeout passed, which records it `timeout`.
enum WorkerAdmission {
    Closed(tokio::sync::AcquireError),
    TimedOut,
}

/// `worker_pool.permit.count`: the blocking pool's worker permits, by
/// `worker_pool.permit.state` = `available` or `used`, read when the meter collects.
static WORKER_PERMIT_COUNT: rift_tracing::ObservableUpDownCounter<1> =
    rift_tracing::ObservableUpDownCounter::declare(
        SCOPE,
        "worker_pool.permit.count",
        "{permit}",
        &["worker_pool.permit.state"],
    );

// Each retained workspace owns two databases whose sizes and queues are observed (index,
// metrics) and one executor; the observation bound holds them all.
const _: () = assert!(
    rift_tracing::OBSERVATIONS_MAX as u64
        >= 3 * rift_protocol::configuration::SERVER_WORKSPACES_MAX
);

/// Reports [`WORKER_PERMIT_COUNT`] of `operations`, a semaphore of `permits` permits, while
/// the executor that holds the returned guard lives: one atomic load of the semaphore per
/// collection. The read holds the semaphore weakly.
fn permit_readings(
    operations: &Arc<Semaphore>,
    permits: usize,
) -> Option<Arc<rift_tracing::ObservationGuard>> {
    let operations = Arc::downgrade(operations);
    WORKER_PERMIT_COUNT
        .observe(move |observation| {
            if let Some(operations) = operations.upgrade() {
                let available = operations.available_permits();
                let used = permits.saturating_sub(available);
                for (state, count) in [("available", available), ("used", used)] {
                    observation.observe([state], u64::try_from(count).unwrap_or(u64::MAX));
                }
            }
        })
        .map(Arc::new)
}

/// Bounded Tokio acceptance for blocking filesystem and parser work.
#[derive(Clone, Debug)]
pub(crate) struct BlockingExecutor {
    pub(crate) operations: Arc<Semaphore>,
    pub(crate) queue_timeout_ms: u64,
    rayon_pool: Arc<ThreadPool>,
    content_cache: rift_index::WorkspaceContentCache,
    /// Keeps the permit counts reported while a clone of the executor lives.
    _permit_readings: Option<Arc<rift_tracing::ObservationGuard>>,
}

impl BlockingExecutor {
    /// Sizes the workspace's pool and queue wait from one accepted
    /// `[server]` table.
    pub(crate) fn for_configuration(server: &ServerConfiguration) -> Result<Self, RiftError> {
        // Acceptance bounds the value to 1..=SERVER_NUM_WORKERS_MAX, so
        // the clamp only guards the usize conversion.
        let workers = usize::try_from(server.num_workers.min(SERVER_NUM_WORKERS_MAX))
            .unwrap_or(1)
            .max(1);
        let rayon_pool = ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|index| format!("rift-index-{index}"))
            .build()
            .map_err(|error| {
                errors::server::read_task()
                    .operation("index worker pool")
                    .detail(error.to_string())
                    .error()
            })?;
        let operations = Arc::new(Semaphore::new(workers));
        Ok(Self {
            _permit_readings: permit_readings(&operations, workers),
            operations,
            queue_timeout_ms: server.worker_queue_timeout.milliseconds(),
            rayon_pool: Arc::new(rayon_pool),
            content_cache: rift_index::WorkspaceContentCache::default(),
        })
    }

    /// Creates an isolated executor for deterministic capacity tests.
    #[cfg(test)]
    pub(crate) fn isolated(operations_max: usize, queue_timeout_ms: u64) -> Self {
        assert!(
            operations_max > 0,
            "blocking operation capacity must be positive: operations_max={operations_max}"
        );
        assert!(
            queue_timeout_ms > 0,
            "blocking queue timeout must be positive: queue_timeout_ms={queue_timeout_ms}"
        );
        let rayon_pool = ThreadPoolBuilder::new()
            .num_threads(operations_max)
            .thread_name(|index| format!("rift-index-{index}"))
            .build()
            .expect("test worker pool must build");
        let operations = Arc::new(Semaphore::new(operations_max));
        Self {
            _permit_readings: permit_readings(&operations, operations_max),
            operations,
            queue_timeout_ms,
            rayon_pool: Arc::new(rayon_pool),
            content_cache: rift_index::WorkspaceContentCache::default(),
        }
    }

    pub(crate) fn content_cache(&self) -> rift_index::WorkspaceContentCache {
        self.content_cache.clone()
    }

    /// Runs one blocking operation after queued, bounded acceptance.
    pub(crate) async fn run<Output>(
        &self,
        operation: &'static str,
        work: impl FnOnce() -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        self.run_with_cancellation(operation, CancellationToken::new(), move |_| work())
            .await
    }

    /// Waits for one worker permit for `operation`, by the queue timeout, or until
    /// `cancellation`.
    ///
    /// The wait is recorded as the lock [`WORKER_PERMIT_LOCK`] from the calling operation,
    /// so a contended wait names that operation and the operation that holds the oldest
    /// permit, and a held permit stays in the table of operations in flight until it drops.
    /// A wait that reaches the queue timeout also publishes that table, which lists the
    /// operations holding every permit. The `worker.queue` span covers the semaphore wait
    /// alone; both spans of a blocking operation sit at debug, since an info filter would
    /// print two closing lines per request and per build.
    async fn admitted(
        &self,
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<WorkerPermit, RiftError> {
        let queue_timeout_ms = self.queue_timeout_ms;
        let queue = rift_tracing::debug_span!(
            "worker.queue",
            component = "worker",
            operation = "worker.queue",
            work = operation
        );
        queue.in_scope(|| {
            rift_tracing::debug!(
                work = operation,
                queue_timeout_ms,
                "worker admission started"
            );
        });
        let operations = Arc::clone(&self.operations);
        let waiting = rift_tracing::lock(WORKER_PERMIT_LOCK).acquire_fallible(async move {
            match tokio::time::timeout(
                Duration::from_millis(queue_timeout_ms),
                queue.instrument(operations.acquire_owned()),
            )
            .await
            {
                Ok(Ok(permit)) => Ok(permit),
                Ok(Err(closed)) => Err(rift_tracing::Refusal::Refused(WorkerAdmission::Closed(
                    closed,
                ))),
                Err(_) => Err(rift_tracing::Refusal::Timeout(WorkerAdmission::TimedOut)),
            }
        });
        let permit = tokio::select! {
            biased;
            () = cancellation.cancelled() => return errors::server::read_cancelled().fail(),
            waited = waiting => waited.map_err(|admission| match admission {
                WorkerAdmission::Closed(error) => errors::server::read_task()
                    .operation(operation)
                    .detail(error.to_string())
                    .error(),
                WorkerAdmission::TimedOut => {
                    rift_tracing::publish_in_flight("worker_queue_timeout");
                    errors::server::read_capacity_timeout().operation(operation).timeout_ms(queue_timeout_ms).error()
                }
            })?,
        };
        Ok(permit)
    }

    /// Runs blocking work with the same token the async caller uses to cancel queue
    /// admission and bounded phase or file work.
    pub(crate) async fn run_with_cancellation<Output>(
        &self,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        self.run_on_blocking_thread(operation, cancellation, move |token, pool| {
            let parent = rift_tracing::Span::current();
            pool.install(move || parent.in_scope(|| work(token)))
        })
        .await
    }

    /// Admits one operation under the same workspace permit as parser work. A serial
    /// database write runs on Tokio's blocking thread; its CPU batches can enter the pool.
    pub(crate) async fn run_on_blocking_thread<Output>(
        &self,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken, &ThreadPool) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        // The admission's timer and lock records, and the held permit the run carries, live
        // on the heap: every blocking operation awaits this body, and its callers' futures
        // sit near `clippy::large_futures`.
        let permit = Box::pin(self.admitted(operation, &cancellation)).await?;
        rift_tracing::debug!(
            component = "worker",
            operation = "worker.queue",
            work = operation,
            "worker admitted"
        );
        if cancellation.is_cancelled() {
            drop(permit);
            return errors::server::read_cancelled().fail();
        }
        let rayon_pool = Arc::clone(&self.rayon_pool);
        Box::pin(
            rift_tracing::debug_span!(
                "worker.run",
                component = "worker",
                operation = "worker.run",
                work = operation
            )
            .instrument(async move {
                // The blocking thread has no ambient span, so the work's own spans attach to
                // the current one explicitly rather than opening a disconnected trace.
                let parent = rift_tracing::Span::current();
                tokio::task::spawn_blocking(move || {
                    let result = parent.in_scope(|| {
                        rift_tracing::debug!(work = operation, "worker execution started");
                        work(&cancellation, &rayon_pool)
                    });
                    // Explicit success-path release; unwinding also drops the owned permit.
                    drop(permit);
                    result
                })
                .await
            }),
        )
        .await
        .map_err(|error| {
            errors::server::read_task()
                .operation(operation)
                .detail(error.to_string())
                .error()
        })?
    }
}

/// Resolves the workspace root the server serves into an absolute path.
///
/// The CLI serves the process working directory, which it names `.`, and every
/// filesystem operation below the root resolves against that same directory, so
/// a relative root reads correctly. A language engine does not: it is
/// addressed in `file://` URIs, which carry no working directory, so a relative
/// root refuses every engine-backed operation. Resolution happens here, where the
/// server takes ownership of the root, rather than at each entry point that could
/// hand one over.
///
/// The operation is lexical: the working directory is prepended, `.` segments drop
/// out, and each `..` cancels the segment before it. Symbolic links keep the
/// spelling the caller used - a link is never followed - because a language engine
/// answers under the root it was handed, and the two must still be the same path.
/// A `..` that follows a link therefore cancels the link's own segment rather than
/// the directory it points at, which is how [`ProjectPath`] already reads a path,
/// and why it refuses `..` in every address below the root.
///
/// [`ProjectPath`]: rift_protocol::path::ProjectPath
fn absolute_root(root: &Path) -> Result<PathBuf, RiftError> {
    let absolute = std::path::absolute(root).map_err(|error| {
        errors::server::read_task()
            .operation("workspace root resolution")
            .detail(error.to_string())
            .error()
    })?;
    let mut segments: Vec<Component<'_>> = Vec::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            // A `..` above the root has nothing to cancel: `/..` is `/`.
            Component::ParentDir => {
                if matches!(segments.last(), Some(Component::Normal(_))) {
                    segments.pop();
                }
            }
            named => segments.push(named),
        }
    }
    Ok(segments.iter().collect())
}

/// Applies accepted lexical collection, connection pool, and transaction bounds.
fn lexical_index_limits(search: &SearchConfiguration) -> LexicalIndexLimits {
    // Acceptance bounds pool_slots to 1..=SEARCH_POOL_SLOTS_MAX and busy_timeout to
    // SEARCH_BUSY_TIMEOUT_MS_MIN..=SEARCH_BUSY_TIMEOUT_MS_MAX, so these clamps only guard the
    // narrowing conversion into the adapter's `u32` fields.
    let pool_slots = u32::try_from(search.pool_slots.min(SEARCH_POOL_SLOTS_MAX))
        .unwrap_or(1)
        .max(1);
    let busy_timeout_ms = u32::try_from(
        search
            .busy_timeout
            .milliseconds()
            .min(SEARCH_BUSY_TIMEOUT_MS_MAX),
    )
    .unwrap_or(1_000);
    LexicalIndexLimits::new(
        LexicalIndexLimits::accepted_units_max(search.lexical.units_max),
        u32::try_from(search.lexical.max_content.bytes()).unwrap_or(u32::MAX),
        u32::try_from(search.lexical.max_matches).unwrap_or(u32::MAX),
        pool_slots,
        busy_timeout_ms,
    )
    .with_documentation_bytes_max(
        usize::try_from(search.lexical.max_documentation.bytes()).unwrap_or(usize::MAX),
    )
    .with_transaction_bounds(
        usize::try_from(search.lexical.transaction_units).unwrap_or(usize::MAX),
        usize::try_from(search.lexical.transaction_size.bytes()).unwrap_or(usize::MAX),
    )
}

/// The shares the ranking inputs fuse under, as `[search.ranking]` set them.
///
/// Acceptance already refused a share outside its range or an all-zero set,
/// so the refusal arm here is a programmer invariant rather
/// than an operating failure.
fn ranking_weights(search: &SearchConfiguration) -> RankingWeights {
    let ranking = &search.ranking;
    RankingWeights::new(
        ranking.identifier_weight,
        ranking.lexical_weight,
        ranking.history_weight,
    )
    .unwrap_or_else(|error| unreachable!("accepted ranking shares must fuse: error={error}"))
}

/// Attaches the search tier to the process's index database.
///
/// [`WorkspaceStorage`] opens the index database once for every store in the process. The
/// server refuses startup when the index database cannot open.
fn open_search_index(storage: &WorkspaceStorage, limits: LexicalIndexLimits) -> Arc<SearchIndex> {
    Arc::new(SearchIndex::attached(storage.database(), limits))
}

/// Captures the workspace-owned values the supervisor needs after startup.
fn index_supervisor_context(
    root: &Path,
    limits: WorkspaceIndexLimits,
    published: &Arc<RwLock<IndexState>>,
    validation: &Arc<IndexValidation>,
    blocking: &BlockingExecutor,
    population: &PopulationLane,
    lexical: &LexicalLane,
) -> IndexSupervisorContext {
    IndexSupervisorContext {
        root: root.to_path_buf(),
        limits,
        published: Arc::clone(published),
        validation: Arc::clone(validation),
        blocking: blocking.clone(),
        population: Some(population.clone()),
        lexical: Some(lexical.clone()),
        context_reader: crate::validation::workspace_context_reader(),
        peers: None,
    }
}

/// The workspace policy one read of committed source applies: what a revision
/// snapshot and a revision comparison both need before they touch git objects.
struct RevisionRead {
    root: std::path::PathBuf,
    limits: rift_index::WorkspaceIndexLimits,
    visibility: SourceVisibility,
    text_inclusion: rift_core::TextFileInclusion,
    languages: rift_core::LanguageFileSelections,
    history: rift_protocol::configuration::HistoryConfiguration,
}

/// One current-tree request's publication, the warning it carries when that
/// publication is served in spite of a recorded rebuild failure, and how long the
/// request-time capture that resolved it took.
struct ResolvedWorkspace {
    published: Arc<PublishedWorkspace>,
    /// True only when request-time validation accepted this publication.
    verified_current: bool,
    stale: Option<ReadWarning>,
    /// The `dependency_context_pending` warning of a read that needs the dependency
    /// context and whose wait for it ended with the context still pending.
    context_pending: Option<ReadWarning>,
    /// Why a Git workspace cannot serve this publication as its current tree. A read that
    /// uses the current tree raises it; a read of committed revisions alone does not.
    current_tree_refusal: Option<Arc<rift_error::RiftError>>,
    /// The request-time capture's time, worker admission included. A traversal checks
    /// the same tree once more after its engine walk, and sizes the time it reserves
    /// for that check from this capture ([`RequestDeadline::walk_end`]).
    capture_elapsed: Duration,
}

impl ResolvedWorkspace {
    /// A publication that answers for the tree as it stands, resolved by a capture that
    /// took `capture_elapsed`.
    const fn current(published: Arc<PublishedWorkspace>, capture_elapsed: Duration) -> Self {
        Self {
            published,
            verified_current: true,
            stale: None,
            context_pending: None,
            current_tree_refusal: None,
            capture_elapsed,
        }
    }

    /// A publication served behind the tree the request-time capture read.
    ///
    /// The answer carries the `stale_index` warning `reason` renders for `captured`
    /// whenever `moved` names something the warning can report.
    ///
    /// In a Git workspace a recorded rebuild failure becomes the refusal a current-tree
    /// read raises; a read of committed revisions alone still answers.
    ///
    /// # Errors
    ///
    /// Returns a configuration refusal.
    fn stale(
        published: Arc<PublishedWorkspace>,
        captured: &TreeCapture,
        moved: Option<CaptureMovement>,
        reason: &StaleIndexReason<'_>,
        phase: wire::ErrorPhase,
        capture_elapsed: Duration,
    ) -> Result<Self, ToolFailure> {
        published.configuration.accepted_for_tool(phase)?;
        // A Git workspace never serves a snapshot a recorded rebuild failure left behind as
        // its current tree. A tree that keeps moving still answers from the last publication.
        if published.reads.has_git_repository()
            && let StaleIndexReason::RebuildFailed(failure) = reason
        {
            let refusal = Arc::clone(&failure.error);
            return Ok(Self {
                published,
                verified_current: false,
                stale: None,
                context_pending: None,
                current_tree_refusal: Some(refusal),
                capture_elapsed,
            });
        }
        let stale = moved.map(|moved| stale_index_warning(&published, captured, moved, reason));
        Ok(Self {
            published,
            verified_current: false,
            stale,
            context_pending: None,
            current_tree_refusal: None,
            capture_elapsed,
        })
    }
}

fn facets_preparing_failure(resolved: &ResolvedWorkspace) -> ToolFailure {
    crate::output::log_warnings(&facets_preparing_warnings(resolved));
    errors::server::read_unavailable()
        .operation("facets read")
        .detail("the selected source is still being prepared")
        .mcp()
        .with_message(crate::output::INDEXING_MESSAGE)
        .tool_failure(wire::ErrorPhase::Read)
}

/// Whether `symbol` belongs to a package or a runtime release, whose facets the global API
/// serves: the project index holds no facts of such a symbol.
fn is_release_symbol(symbol: &rift_protocol::read::SymbolFqdn) -> bool {
    !symbol.namespace().is_local()
}

fn facets_preparing_warnings(resolved: &ResolvedWorkspace) -> Vec<ReadWarning> {
    let mut warnings = Vec::new();
    if let Some(stale) = resolved.stale.clone() {
        warnings.push(stale);
    }
    warnings.extend(resolved.context_pending.clone());
    if let Some(warning) = resolved
        .published
        .preparation
        .as_ref()
        .and_then(crate::validation::LocalIndexPreparation::warning)
    {
        warnings.push(warning);
    }
    warnings
}

/// A read result's warnings, so the one gate every current-tree read passes can add the
/// `stale_index` warning without knowing the result's shape.
pub(crate) trait ReadAnswer {
    /// The warnings this answer carries.
    fn warnings_mut(&mut self) -> &mut Vec<ReadWarning>;
}

impl ReadAnswer for SymbolLookupResult {
    fn warnings_mut(&mut self) -> &mut Vec<ReadWarning> {
        &mut self.warnings
    }
}

impl ReadAnswer for SearchResult {
    fn warnings_mut(&mut self) -> &mut Vec<ReadWarning> {
        &mut self.warnings
    }
}

impl ReadAnswer for SymbolFacets {
    fn warnings_mut(&mut self) -> &mut Vec<ReadWarning> {
        &mut self.warnings
    }
}

/// Most bytes one read warning's `detail` carries: the bound the served schema advertises
/// for it, applied to a failure's rendering before it reaches the wire.
const WARNING_DETAIL_BYTES_MAX: usize = 4096;

/// Most moved paths one `stale_index` detail names before it counts the rest.
const STALE_INDEX_PATHS_MAX: usize = 5;

/// What a read must resolve before its next request-time capture.
#[derive(Clone, Copy, Debug)]
enum ReadWait {
    /// The first capture checks content even when observations are ahead.
    Capture,
    /// Changed source waits for publication, or for an index capture superseded after
    /// the read's last capture began.
    Rebuild {
        /// The latest superseded epoch recorded before that capture began.
        superseded_seen: u64,
    },
    /// Changed configuration waits for acceptance and publication.
    Configuration,
}

/// One read's previous request-time capture, and the rebuild it asked for.
///
/// A later capture that found the same tree and configuration found nothing that
/// capture did not already ask for, so it asks for nothing again and proves no movement.
struct PreviousCapture {
    tree: TreeCapture,
    configuration: ConfigurationFingerprint,
    /// The observation epoch the capture's rebuild request moved the counter to.
    requested_epoch: u64,
    /// The latest superseded epoch recorded before the capture began.
    superseded_seen: u64,
}

/// One request-time tree capture for its reconciliation attempt.
struct ReconciliationCapture {
    tree: TreeCapture,
    configuration: ConfigurationFingerprint,
    capture_elapsed: Duration,
}

/// The last capture retained when bounded reconciliation cannot get a publication.
struct SpentCapture {
    current: Arc<PublishedWorkspace>,
    tree: TreeCapture,
    changes: PathChanges,
    moved: Option<CaptureMovement>,
    capture_elapsed: Duration,
}

impl SpentCapture {
    fn release(self) {
        let current = self.current;
        // This can be the last owner of the previous publication, including its
        // warmed read tables. The capture's successful replacement need not wait
        // for those tables to be freed.
        drop(tokio::task::spawn_blocking(move || {
            rift_tracing::traced!(
                component = "index",
                operation = "index.retire_publication",
                { drop(current) }
            );
        }));
    }
}

impl PreviousCapture {
    /// Whether a later capture found the tree and configuration this one did.
    fn matches(&self, tree: &TreeCapture, configuration: ConfigurationFingerprint) -> bool {
        self.tree == *tree && self.configuration == configuration
    }

    /// Whether a later capture is owed this capture's rebuild and nothing more.
    ///
    /// It is when `tree` and `configuration` match this capture and `current` still
    /// predates the rebuild this capture asked for.
    fn awaits_publication(
        &self,
        current: &PublishedWorkspace,
        tree: &TreeCapture,
        configuration: ConfigurationFingerprint,
    ) -> bool {
        self.matches(tree, configuration) && current.epoch < self.requested_epoch
    }
}

/// How a stale answer names a publication the tree has moved past.
const PUBLISHED_BEHIND: &str = "published behind";

/// What a publication is behind: `files` changed files, or the configuration alone when
/// the request-time capture found no changed file.
fn published_behind(files: usize) -> String {
    match files {
        0 => format!("{PUBLISHED_BEHIND} a configuration change"),
        1 => format!("{PUBLISHED_BEHIND} 1 changed file"),
        files => format!("{PUBLISHED_BEHIND} {files} changed files"),
    }
}

/// Why an answer is served from a publication the request-time capture found behind the
/// tree.
enum StaleIndexReason<'a> {
    /// The rebuild recorded past that publication failed.
    RebuildFailed(&'a RecordedRebuildFailure),
    /// The publication is behind the observation, or an index capture was superseded,
    /// while the request's own captures found the tree moving.
    RebuildSuperseded {
        /// The filesystem epoch no publication answers yet.
        epoch: u64,
        /// What this request's exact capture found ahead of the publication.
        changes: &'a PathChanges,
    },
    /// The tree kept moving ahead of the publication until the read's wait for the rebuild
    /// ended or its bounded reconciliation attempts ran out, so the request never captured
    /// the tree the publication was built for.
    TreeKeptMoving {
        /// What the last attempt's capture found ahead of the publication.
        changes: &'a PathChanges,
    },
}

impl StaleIndexReason<'_> {
    /// The reason's own rendering, with what the answer was served from, bounded by
    /// `WARNING_DETAIL_BYTES_MAX`.
    fn detail(
        &self,
        index_tree_revision: &TreeRevision,
        captured_tree_revision: &TreeRevision,
        moved: CaptureMovement,
    ) -> String {
        let served = served_from(index_tree_revision, captured_tree_revision, moved);
        let detail = match self {
            Self::RebuildFailed(failure) => failure.detail(&served),
            Self::RebuildSuperseded { epoch, changes } => {
                let found = moved_paths(changes).map_or_else(
                    || "the configuration file moved".to_owned(),
                    |named| format!("{named} moved"),
                );
                let behind = published_behind(changes.paths().count());
                format!(
                    "the index is {behind} at epoch {epoch}; the request-time capture \
                     found {found}{served}; the index supervisor keeps rebuilding the \
                     changed files"
                )
            }
            Self::TreeKeptMoving { changes } => {
                let found = moved_paths(changes).map_or_else(
                    || "the configuration file moved".to_owned(),
                    |named| format!("{named} moved"),
                );
                format!(
                    "the workspace stayed ahead of the publication while the read waited \
                     for its rebuild (at most {STALE_FRESHNESS_WAIT:?} and \
                     {INDEX_CAPTURE_ATTEMPTS_MAX} bounded reconciliation attempts), \
                     and the last capture found {found}{served}; \
                     the rebuild those changes asked for publishes next"
                )
            }
        };
        bounded_detail(detail, WARNING_DETAIL_BYTES_MAX)
    }
}

/// Resolves the last bounded capture as stale, or reports that no current read was available.
fn finish_reconciliation(
    wait: ReadWait,
    spent: Option<SpentCapture>,
    phase: wire::ErrorPhase,
) -> Result<ResolvedWorkspace, ToolFailure> {
    if matches!(wait, ReadWait::Rebuild { .. })
        && let Some(spent) = spent
    {
        let reason = StaleIndexReason::TreeKeptMoving {
            changes: &spent.changes,
        };
        return ResolvedWorkspace::stale(
            spent.current,
            &spent.tree,
            spent.moved,
            &reason,
            phase,
            spent.capture_elapsed,
        );
    }
    errors::server::read_unavailable()
        .operation("current workspace read")
        .detail("workspace changed across bounded reconciliation attempts")
        .mcp()
        .tool_failure(phase)
        .fail()
}

/// The `stale_index` warning an answer served from `published` carries, naming the tree
/// revision the captured tree publishes as and, when that is the published one, what
/// `moved` instead. `reason` says why the publication answered.
///
/// A capture that found a file moved names the serial after the published one; a capture
/// that found only the configuration file moved names the published revision itself.
fn stale_index_warning(
    published: &PublishedWorkspace,
    captured: &TreeCapture,
    moved: CaptureMovement,
    reason: &StaleIndexReason<'_>,
) -> ReadWarning {
    let index_tree_revision = TreeRevision(published.reads.tree_revision().to_owned());
    let captured_tree_revision = if captured.is_current() {
        index_tree_revision.clone()
    } else {
        TreeRevision(published.reads.workspace_revision().successor().to_string())
    };
    let detail = reason.detail(&index_tree_revision, &captured_tree_revision, moved);
    ReadWarning::StaleIndex {
        index_tree_revision,
        captured_tree_revision,
        detail,
    }
}

/// What the answer was served from: the published snapshot when every file still holds
/// what its tree revision names, and that snapshot rather than the captured tree revision
/// when one does not.
fn served_from(
    index_tree_revision: &TreeRevision,
    captured_tree_revision: &TreeRevision,
    moved: CaptureMovement,
) -> String {
    if index_tree_revision == captured_tree_revision {
        format!(
            "; every file still holds what tree revision {index} names, and {moved}, so \
             the answer was served from the published snapshot",
            index = index_tree_revision.0,
            moved = moved.clause(),
        )
    } else {
        format!(
            ", so the answer was served from the snapshot at tree revision {index} rather \
             than the captured tree revision {captured}",
            index = index_tree_revision.0,
            captured = captured_tree_revision.0,
        )
    }
}

/// The paths one comparison found moved, at most `STALE_INDEX_PATHS_MAX` of them with
/// the rest counted, or nothing when no path moved.
///
/// Shared with the startup capture's own refusal, so both name what moved in one
/// spelling under one bound.
pub(crate) fn moved_paths(changes: &PathChanges) -> Option<String> {
    let mut paths = changes.iter().map(|(path, _)| path.as_str());
    let named: Vec<&str> = paths.by_ref().take(STALE_INDEX_PATHS_MAX).collect();
    if named.is_empty() {
        return None;
    }
    let remaining = paths.count();
    let named = named.join(", ");
    Some(if remaining == 0 {
        named
    } else {
        format!("{named} and {remaining} more")
    })
}

/// The request-time capture a test forces in place of reading the tree.
#[cfg(test)]
type ForcedTreeCapture = dyn Fn(&PublishedWorkspace) -> Result<(TreeCapture, ConfigurationFingerprint), RiftError>
    + Send
    + Sync;

/// The forced capture one server holds, absent in every served run.
///
/// Reaching every retry arm of the bounded reconciliation loop by racing real filesystem
/// events is not reproducible; forcing the capture the loop runs makes each arm a plain
/// function call.
///
/// The capture comes back after its delay, which a test sets to stand in for the time a
/// large tree takes: the delay is an asynchronous wait, so a request deadline can pass
/// during it as it passes during a capture on the worker pool.
#[cfg(test)]
#[derive(Clone, Default)]
struct ForcedCapture(Arc<std::sync::Mutex<Option<DelayedCapture>>>);

/// One forced capture and the delay before each of its answers.
#[cfg(test)]
type DelayedCapture = (Arc<ForcedTreeCapture>, Duration);

#[cfg(test)]
impl ForcedCapture {
    /// The forced capture and its delay, when one is installed.
    fn installed(&self) -> Option<DelayedCapture> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
impl std::fmt::Debug for ForcedCapture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ForcedCapture")
    }
}

#[cfg(test)]
impl RiftMcp {
    /// Builds a settled fixture through the production preparation path before starting
    /// its event loop. Tests of startup use `build` or `assemble` directly instead.
    pub(crate) async fn build_settled(
        root: &Path,
        limits: WorkspaceIndexLimits,
    ) -> Result<Self, RiftError> {
        Ok(Self::assemble_settled(
            absolute_root(root)?,
            limits,
            None,
            BuildCheckout::Unversioned,
            workspace_watcher,
            LexicalLane::spawn,
            None,
        )
        .await?
        .supervised()
        .await
        .with_settled_dependency_context()
        .await)
    }

    /// The fixture once its startup's second publication, the one with the dependency
    /// context known, is the current one; a fixture is not settled before it. The wait is
    /// the one a read that needs the context makes, bounded at 30 s.
    async fn with_settled_dependency_context(self) -> Self {
        let current = Arc::clone(&self.published.read().await.current);
        let bound = tokio::time::Instant::now() + Duration::from_secs(30);
        let known = self.dependency_context_known_by(current, bound).await;
        assert_eq!(
            known.reads.dependency_context_state(),
            rift_server::DependencyContextState::Known,
            "the fixture's dependency context stayed pending"
        );
        self
    }

    /// The index of the current publication.
    pub(crate) async fn published_index(&self) -> Arc<rift_index::WorkspaceIndex> {
        self.published
            .read()
            .await
            .current
            .reads
            .workspace_index_handle()
    }

    /// Replaces the fixture's complete publication with a new preparation snapshot.
    pub(crate) async fn publish_preparing_fixture(&self) -> Result<(), RiftError> {
        let current = Arc::clone(&self.published.read().await.current);
        let (preparing, _) = crate::validation::empty_workspace_preparation(
            &self.root,
            self.limits,
            current.configuration.clone(),
            current.epoch,
            &self.blocking.content_cache(),
        )?;
        self.published.write().await.current = preparing;
        Ok(())
    }

    /// Waits until the lexical lane has committed the current publication, so a graph
    /// search ranks from the store instead of answering that the commit is still pending.
    /// The initial preparation hands that write to the lane when it publishes and returns
    /// without waiting for it.
    pub(crate) async fn lexical_committed(&self) -> Result<(), RiftError> {
        const LEXICAL_COMMIT_MAX: Duration = Duration::from_secs(120);
        let lane = &self.lexical;
        let published = Arc::clone(&self.published.read().await.current);
        let revision = published.reads.tree_revision();
        let wait = async {
            loop {
                let landed = lane.landed();
                match lane.commit_report(revision).state {
                    LexicalCommitState::Settled => return Ok(()),
                    LexicalCommitState::Owed { cause } => {
                        return Err(crate::index_management::unavailable(
                            "lexical commit",
                            cause,
                        ));
                    }
                    LexicalCommitState::Committing => landed.await,
                }
            }
        };
        tokio::time::timeout(LEXICAL_COMMIT_MAX, wait)
            .await
            .map_err(|_| {
                crate::index_management::unavailable(
                    "lexical commit",
                    "the lexical write did not land",
                )
            })?
    }

    /// Builds a storage-backed fixture after production preparation completes.
    async fn build_settled_with_storage(
        root: &Path,
        limits: WorkspaceIndexLimits,
        storage: WorkspaceStorage,
        checkout: BuildCheckout,
    ) -> Result<Self, RiftError> {
        Ok(Self::assemble_settled(
            absolute_root(root)?,
            limits,
            Some(storage),
            checkout,
            workspace_watcher,
            LexicalLane::spawn,
            None,
        )
        .await?
        .supervised()
        .await
        .with_settled_dependency_context()
        .await)
    }

    /// Lets existing publication tests start from completed source facts while retaining
    /// ownership of the watcher and the supervisor's event queue.
    async fn assemble_settled(
        root: PathBuf,
        limits: WorkspaceIndexLimits,
        storage: Option<WorkspaceStorage>,
        checkout: BuildCheckout,
        watch: impl WatchWorkspace,
        spawn_lexical: impl FnOnce(
            Arc<SearchIndex>,
            BlockingExecutor,
            CancellationToken,
            Arc<str>,
        ) -> LexicalLane,
        history_gate: Option<AnalysisGate>,
    ) -> Result<AssembledServer, RiftError> {
        let assembled = Self::assemble(
            root,
            limits,
            storage,
            checkout,
            watch,
            spawn_lexical,
            history_gate,
        )
        .await?;
        crate::validation::prepare_initial_workspace(&assembled.context).await?;
        Ok(assembled)
    }

    /// Forces `capture` as the request-time capture every later request runs.
    fn force_capture(
        &self,
        capture: impl Fn(
            &PublishedWorkspace,
        ) -> Result<(TreeCapture, ConfigurationFingerprint), RiftError>
        + Send
        + Sync
        + 'static,
    ) {
        self.force_capture_after(Duration::ZERO, capture);
    }

    /// Forces `capture` as the request-time capture every later request runs, each one
    /// answered `delay` after it is asked for.
    fn force_capture_after(
        &self,
        delay: Duration,
        capture: impl Fn(
            &PublishedWorkspace,
        ) -> Result<(TreeCapture, ConfigurationFingerprint), RiftError>
        + Send
        + Sync
        + 'static,
    ) {
        *self
            .forced_capture
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((Arc::new(capture), delay));
    }
}

/// What a request-time capture found moved against the publication a read is served
/// from, when the two do not match: the recorded files, the configuration file, or both.
///
/// The `stale_index` detail names it when every file still holds what the published tree
/// revision names, since the two revisions the warning carries are then equal and say
/// nothing about what moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureMovement {
    /// Recorded files moved; the configuration file did not.
    RecordedFiles,
    /// The configuration file moved; no recorded file did.
    Configuration,
    /// Recorded files and the configuration file moved.
    RecordedFilesAndConfiguration,
}

impl CaptureMovement {
    /// Classifies the request's already-computed path changes and configuration movement.
    /// Nothing when its capture matches the publication.
    fn from_changes(changes: &PathChanges, configuration_moved: bool) -> Option<Self> {
        let recorded_files_moved = !changes.is_empty();
        match (recorded_files_moved, configuration_moved) {
            (true, false) => Some(Self::RecordedFiles),
            (false, true) => Some(Self::Configuration),
            (true, true) => Some(Self::RecordedFilesAndConfiguration),
            (false, false) => None,
        }
    }

    /// The clause naming what moved, for a detail whose two tree revisions are equal.
    const fn clause(self) -> &'static str {
        match self {
            Self::RecordedFiles => "recorded files moved",
            Self::Configuration => "the configuration file moved",
            Self::RecordedFilesAndConfiguration => {
                "recorded files and the configuration file moved"
            }
        }
    }
}

/// The rebuild failure recorded past the served publication, as one request meets it.
#[derive(Clone, Debug)]
struct RecordedRebuildFailure {
    /// The filesystem epoch whose rebuild failed.
    epoch: u64,
    /// The filesystem epoch the tree is at now.
    observed_epoch: u64,
    error: Arc<RiftError>,
}

impl RecordedRebuildFailure {
    /// The failure's own rendering with its causes, naming the failed and observed
    /// epochs, what `served` says the answer came from, and the retry.
    ///
    /// [`StaleIndexReason::detail`] renders `served` and applies
    /// `WARNING_DETAIL_BYTES_MAX` to the whole line.
    fn detail(&self, served: &str) -> String {
        use std::fmt::Write as _;

        let mut detail = format!(
            "the index rebuild for filesystem epoch {failed} failed and the tree is at epoch \
             {observed}{served}: {error}",
            failed = self.epoch,
            observed = self.observed_epoch,
            error = self.error,
        );
        for cause in rift_error::causes(&*self.error) {
            let _ = write!(detail, "; caused by: {cause}");
        }
        detail.push_str("; the next filesystem event retries the rebuild");
        detail
    }
}

/// `detail` cut to at most `bytes_max` bytes on a character boundary.
fn bounded_detail(mut detail: String, bytes_max: usize) -> String {
    if detail.len() <= bytes_max {
        return detail;
    }
    let mut boundary = bytes_max;
    while !detail.is_char_boundary(boundary) {
        boundary -= 1;
    }
    detail.truncate(boundary);
    detail
}

/// Whether one search request reads the rows retained revisions hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HistoryRead {
    /// The request reads retained revisions after the served tree.
    Kept,
    /// The request reads the served tree alone.
    Skipped,
}

impl HistoryRead {
    const fn of(kept: bool) -> Self {
        if kept { Self::Kept } else { Self::Skipped }
    }
}

/// What the search store answered for both query phases of one request.
#[derive(Debug)]
struct PhasedRanking {
    precise: Vec<RankingInput>,
    broad: Vec<RankingInput>,
    lexical_truncated_at: Option<u32>,
    /// The document frequencies a body match scores declarations with, read beside the
    /// ranking; absent for a query carrying no term.
    file_rows: Option<FileRowFrequencies>,
    /// Rows retained revisions hold and the served tree does not, when the request read
    /// some. Boxed, so an answer with none stays small.
    history: Option<Box<HistoryRows>>,
}

/// History rows, best first, and the snapshot they were read in.
type HistoryRows = (
    Vec<rift_index::repository_generation::HistoryMatch>,
    RepositoryRead,
);

/// The ranking one search request merges, and what the search index's own state adds to
/// that answer's warnings.
///
/// The search store is read under the tree revision the request captured. A store that
/// does not hold that tree because the lexical lane is still committing it, or missed a
/// commit, contributes no ranking and says so in a warning naming the revision; a store
/// that has moved past the captured tree contributes no ranking and no warning, because
/// the request recaptures the newer publication instead. A store that will not answer at
/// all until an operator acts carries the same warning with that reason.
#[derive(Debug, Default)]
struct SearchRanking {
    answer: StoreAnswer,
    warnings: Vec<ReadWarning>,
    lexical_commit_pending: bool,
}

impl SearchRanking {
    /// No store ranking, for the reason `detail` states. The identifier ranking answers
    /// alone, under the shares `weights` carries.
    fn unavailable(detail: &str, weights: RankingWeights) -> Self {
        Self {
            answer: StoreAnswer::without_store(weights),
            warnings: vec![ReadWarning::LexicalRankingUnavailable {
                detail: detail.to_owned(),
            }],
            lexical_commit_pending: false,
        }
    }

    /// No store ranking and no reason to report: the request never consulted the store.
    fn without_store(weights: RankingWeights) -> Self {
        Self::unranked(StoreAnswer::without_store(weights))
    }

    /// `answer` as it stands, with nothing about the store to report.
    const fn unranked(answer: StoreAnswer) -> Self {
        Self {
            answer,
            warnings: Vec::new(),
            lexical_commit_pending: false,
        }
    }
}

/// What one revision-qualified store answer means for the request that captured
/// `tree_revision`, given where that revision stands with the lexical lane.
///
/// Nothing means the store has moved past the captured tree to a newer publication, which
/// asks the request to capture the publication the store already answers for. A store
/// that does not hold the captured tree while the lane is still committing it, or after
/// the lane missed a commit, ranks nothing and says which, naming the revision. A ranking
/// the lexical store cut at its bound carries that cut as a warning, since hits past the
/// bound never reach a page.
fn ranking_of(
    searched: RevisionScoped<PhasedRanking>,
    tree_revision: &str,
    commit_state: LexicalCommitState,
    weights: RankingWeights,
) -> Option<SearchRanking> {
    match (searched, commit_state) {
        (RevisionScoped::Matched(phased), _) => {
            let warnings = phased
                .lexical_truncated_at
                .map(lexical_truncated)
                .into_iter()
                .collect();
            let answer = StoreAnswer::new(phased.precise, phased.broad, weights)
                .with_file_rows(phased.file_rows);
            Some(SearchRanking {
                answer: match phased.history {
                    Some(history) => answer.with_history(history.0, history.1),
                    None => answer,
                },
                warnings,
                lexical_commit_pending: false,
            })
        }
        (_, LexicalCommitState::Committing) => Some(SearchRanking {
            lexical_commit_pending: true,
            ..SearchRanking::unavailable(
                &format!(
                    "the lexical index is still committing tree revision {tree_revision}, so the \
                     answer was ranked by identifier matching alone; resend the request once the \
                     commit lands"
                ),
                weights,
            )
        }),
        (_, LexicalCommitState::Owed { cause }) => Some(SearchRanking::unavailable(
            &bounded_detail(
                format!(
                    "the lexical index missed a commit and compares every file with the \
                     digests it recorded under the next publication, so the answer for tree \
                     revision {tree_revision} was ranked by identifier matching alone: {cause}"
                ),
                WARNING_DETAIL_BYTES_MAX,
            ),
            weights,
        )),
        (RevisionScoped::OtherRevision(_), LexicalCommitState::Settled) => None,
        (RevisionScoped::NoRevision, LexicalCommitState::Settled) => {
            Some(SearchRanking::unavailable(
                &format!(
                    "the lexical index holds no indexed tree and no commit is under way for \
                     tree revision {tree_revision}, so the answer was ranked by identifier \
                     matching alone; rift server logs names what the lexical lane did, and a \
                     restart retries it"
                ),
                weights,
            ))
        }
    }
}

/// The least a walk reserves before the request's deadline, as a share of the request
/// budget: a tenth. Closing the walk's document and building the answer with its warning
/// fit inside it; [`WALK_CAPTURE_RESERVE_FACTOR`] sizes the reserve past it for a tree
/// whose check takes longer.
const WALK_BUDGET_RESERVE_DIVISOR: u32 = 10;

/// How long a read that holds a complete publication behind the tree waits for the pending
/// rebuild to publish before it answers from that publication, marked stale.
///
/// The window covers the republication of a small edit, so a read that follows one still
/// answers current. It is a bound of its own, not a share of the request budget, and only
/// the first read of a pending rebuild spends it
/// ([`IndexValidation::fell_back_from`](crate::validation::IndexValidation::fell_back_from)).
const STALE_FRESHNESS_WAIT: Duration = Duration::from_secs(1);

/// The share of a request's remaining budget a read may wait for a pending dependency
/// context: one part in this many. The rest of the budget must still hold the answer
/// itself, which the read builds after the wait whether the context arrived or not.
const CONTEXT_WAIT_BUDGET_DIVISOR: u32 = 2;

/// The time a read that answers from a publication behind the tree keeps before its
/// deadline for that answer: preparing the graph, evaluating, and building the answer
/// with its `stale_index` warning. A request whose budget is no longer than this reserve
/// does not wait for the pending rebuild at all.
const STALE_ANSWER_RESERVE: Duration = Duration::from_secs(2);

/// How long past its own deadline one engine read of an inventory file may run before the
/// read is dropped.
///
/// The read ends itself at its deadline: the session cancels the requests it still waits
/// for and the read reports the file unsettled, so no frame is cut part-written and the
/// engine keeps running. Dropping the read is the last bound, for a write the engine does
/// not read. A graph read reserves this grace before revalidating the tree and evaluating
/// the graph answer.
const ENGINE_READ_GRACE: Duration = Duration::from_millis(50);

/// How many request-time captures of the same tree a walk reserves time for after it
/// ends: the one check that decides whether its answer stands, twice over.
///
/// Two captures of one unchanged tree run the same directory walk and the same stat per
/// file seconds apart, so the request's own capture predicts the check after the walk.
/// The factor covers a check that runs slower than the capture it is predicted from,
/// such as one queued behind other work on the worker pool.
const WALK_CAPTURE_RESERVE_FACTOR: u32 = 2;

/// One read's wait for pending rebuilds while it holds a complete publication behind the
/// tree: every such wait the read makes ends at the same instant, set when the first one
/// begins.
struct FreshnessWait {
    deadline: RequestDeadline,
    end: Option<FreshnessEnd>,
}

/// Where one read's wait for a pending rebuild ends.
#[derive(Clone, Copy, Debug)]
struct FreshnessEnd {
    at: tokio::time::Instant,
    window: FreshnessWindow,
}

/// Whether a read's wait gave the pending rebuild its whole freshness window.
///
/// Only a whole window is recorded as a fallback: a read whose answer reserve cut the wait
/// short proves nothing about the rebuild, so it must not spare a later read the wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FreshnessWindow {
    /// The wait lasted [`STALE_FRESHNESS_WAIT`].
    Whole,
    /// [`STALE_ANSWER_RESERVE`] ended the wait first.
    CutByReserve,
}

impl FreshnessWait {
    /// The wait of a read that carries `deadline`, not yet begun.
    const fn within(deadline: RequestDeadline) -> Self {
        Self {
            deadline,
            end: None,
        }
    }

    /// Where the read stops waiting, [`RequestDeadline::freshness_end`] of the moment its
    /// first wait began.
    fn end(&mut self) -> FreshnessEnd {
        let deadline = self.deadline;
        *self
            .end
            .get_or_insert_with(|| deadline.freshness_end(tokio::time::Instant::now()))
    }
}

tokio::task_local! {
    /// The deadline a list read set for every entry it reads.
    static LIST_DEADLINE: RequestDeadline;
}

/// The instant every readiness wait inside one request must end by.
///
/// `[server] readiness_timeout` bounds one request, not each wait that request makes. A
/// search can wait for a publication, recapture when the tree moves, and wait for language
/// engine references. The deadline is taken once, where the request enters, and each wait
/// spends what remains.
///
/// A wait started past the deadline still resolves whatever is already available:
/// `tokio::time::timeout_at` polls its future before its timer, so a publication the
/// server already holds answers rather than refusing on a spent budget.
#[derive(Clone, Copy, Debug)]
struct RequestDeadline {
    at: tokio::time::Instant,
    budget: Duration,
}

impl RequestDeadline {
    /// The deadline a request entering now gets from `budget`.
    fn starting(budget: Duration) -> Self {
        Self {
            at: tokio::time::Instant::now() + budget,
            budget,
        }
    }

    /// The instant the request's readiness waits end at.
    fn at(self) -> tokio::time::Instant {
        self.at
    }

    /// The whole budget the request was given, which a refusal reports it spent.
    fn budget(self) -> Duration {
        self.budget
    }

    /// How much of the budget the request has waited so far, the whole budget once it is
    /// spent.
    fn waited(self) -> Duration {
        self.budget.saturating_sub(self.remaining())
    }

    /// The instant a read that began waiting for a pending rebuild at `wait_started` stops
    /// waiting and answers from the complete publication its last capture found behind the
    /// tree, marked stale.
    ///
    /// The wait lasts [`STALE_FRESHNESS_WAIT`] and never runs into the
    /// [`STALE_ANSWER_RESERVE`] kept before the deadline. Only that wait ends here: a read
    /// with no complete publication to answer from waits until [`RequestDeadline::at`].
    fn freshness_end(self, wait_started: tokio::time::Instant) -> FreshnessEnd {
        let window_end = wait_started + STALE_FRESHNESS_WAIT;
        match self.at.checked_sub(STALE_ANSWER_RESERVE) {
            Some(answer_start) if window_end <= answer_start => FreshnessEnd {
                at: window_end,
                window: FreshnessWindow::Whole,
            },
            reserve => FreshnessEnd {
                at: reserve.unwrap_or(wait_started),
                window: FreshnessWindow::CutByReserve,
            },
        }
    }

    /// What is left of the budget for readiness waits, zero once it is spent.
    fn remaining(self) -> Duration {
        self.at
            .saturating_duration_since(tokio::time::Instant::now())
    }

    /// Whether nothing is left to wait with, so another wait would only read what is
    /// already at hand.
    fn is_spent(self) -> bool {
        self.remaining().is_zero()
    }

    /// The instant a traversal's engine walk stops waiting for readiness and abandons a
    /// retry still in flight, so the work after it fits before [`RequestDeadline::at`].
    ///
    /// The walk reserves the larger of a tenth of the budget
    /// ([`WALK_BUDGET_RESERVE_DIVISOR`]) and [`WALK_CAPTURE_RESERVE_FACTOR`] times
    /// `capture_elapsed`, the request-time capture of the tree the walk is checked
    /// against when it ends. A reserve past the budget is held at the budget: the walk's
    /// waits end where the request began, so the walk makes only its first attempt.
    fn walk_end(self, capture_elapsed: Duration) -> tokio::time::Instant {
        let floor = self.budget / WALK_BUDGET_RESERVE_DIVISOR;
        let check = capture_elapsed.saturating_mul(WALK_CAPTURE_RESERVE_FACTOR);
        self.at - floor.max(check).min(self.budget)
    }

    /// Ends graph engine waits before their cleanup, tree revalidation, and graph evaluation
    /// spend the rest of the same request budget.
    fn graph_walk_end(self, capture_elapsed: Duration) -> tokio::time::Instant {
        let evaluation = self.budget / WALK_BUDGET_RESERVE_DIVISOR;
        let revalidation = capture_elapsed.saturating_mul(WALK_CAPTURE_RESERVE_FACTOR);
        let reserve = ENGINE_READ_GRACE
            .saturating_add(revalidation)
            .saturating_add(evaluation);
        self.at - reserve.min(self.budget)
    }

    /// The instant a graph query stops acquiring engine facts and evaluates the captured
    /// ones.
    ///
    /// [`RequestDeadline::graph_walk_end`] ends the engine's own waits. Mapping an answer,
    /// naming its package targets, and revalidating the tree follow those waits and take as
    /// long as the workspace and the worker pool make them, so this instant holds the
    /// evaluation share of the budget for the graph evaluation itself.
    fn graph_acquisition_end(self) -> tokio::time::Instant {
        self.at - self.budget / WALK_BUDGET_RESERVE_DIVISOR
    }
}

/// Why one read of the full-text store produced no ranking.
#[derive(Debug)]
enum StoreReadFailure {
    /// The workspace database handed the read no pooled connection within
    /// `[search] busy_timeout`, so the store answered nothing and the request
    /// ranks without it.
    ConnectionUnavailable,
    /// The store refused, and the request refuses with it.
    Refused(ToolFailure),
}

use rift_index::repository_generation::RepositoryRead;

impl From<RiftError> for StoreReadFailure {
    fn from(error: RiftError) -> Self {
        if is_connection_unavailable(&error) {
            rift_tracing::warn!(
                component = "search",
                operation = "search.store",
                %error,
                "the full-text store got no pooled connection; the answer ranks without it"
            );
            return Self::ConnectionUnavailable;
        }
        Self::Refused(error.mcp().tool_failure(wire::ErrorPhase::Read))
    }
}

/// The `lexical_ranking_unavailable` detail for a store read that got no
/// pooled connection.
const STORE_CONNECTION_UNAVAILABLE: &str = "the workspace search database handed this request no connection: every one of its \
     `[search] pool_slots` stayed in use past `[search] busy_timeout`, so the answer was \
     ranked by identifier matching alone; a resent request reads the store again";

/// The warning a lexical ranking cut at `matches_max` carries: hits past that bound never
/// reach a page, so the caller narrows `query` rather than paging on.
fn lexical_truncated(matches_max: u32) -> ReadWarning {
    ReadWarning::LexicalRankingTruncated {
        matches_max: u64::from(matches_max),
    }
}

/// Proves the path matcher can select at most one physical path for lexical ranking.
fn exact_lexical_path(params: &SearchParams) -> Option<rift_core::ProjectPath> {
    let paths = params.paths.as_ref()?;
    let [include] = paths.include.as_slice() else {
        return None;
    };
    let path = include.0.as_str();
    if params.scope != SearchScope::Local
        || !paths.force_include.is_empty()
        || path.is_empty()
        || !path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'.' | b'-'))
    {
        return None;
    }
    // A slash anchors the whole path in the glob matcher. A basename can also
    // be used when the exclusion removes all nested paths.
    if !path.contains('/') && !matches!(paths.exclude.as_slice(), [exclude] if exclude.0 == "*/**")
    {
        return None;
    }
    rift_core::ProjectPath::new(path).ok()
}

/// Fixture package context uses manifest pins without running version probes.
#[cfg(test)]
pub(crate) const HERMETIC_TABLES: &str = "[dependencies]\nresolution = \"static\"\n";

/// Writes `root`'s `rift.toml`: the hermetic tables, then `configuration`.
///
/// A table header ends where the next one begins, so a fixture's own table follows
/// unchanged and still proves whatever it carries.
///
/// # Errors
///
/// Returns the write's own failure.
#[cfg(test)]
pub(crate) fn hermetic_workspace(root: &Path, configuration: &str) -> std::io::Result<()> {
    let contents = format!("{HERMETIC_TABLES}{configuration}");
    std::fs::write(root.join("rift.toml"), contents)
}

/// One request capture's files and the watcher position that selected them.
#[derive(Debug, Default)]
struct RequestCapture {
    files: Arc<LastCapture>,
    selection: Option<(u64, ConfigurationFingerprint)>,
}

impl RequestCapture {
    /// Installs the checked capture unless a concurrent request already supplied one
    /// while this request was using the startup capture.
    fn install(
        &mut self,
        next: LastCapture,
        selection: (u64, ConfigurationFingerprint),
        previous: Option<&Arc<LastCapture>>,
        reused_selection: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), RiftError> {
        if let Some(previous) = previous {
            if cancellation.is_cancelled() {
                return errors::server::read_cancelled().fail();
            }
            let install = Arc::ptr_eq(&self.files, previous);
            rift_tracing::debug!(
                component = "index",
                operation = "capture.prepared",
                reused_selection,
                install,
                capture = ?next,
            );
            if !install {
                return Ok(());
            }
        }
        *self = Self {
            files: Arc::new(next),
            selection: Some(selection),
        };
        Ok(())
    }
}

/// Workspace MCP server: reads serve an immutable snapshot rebuilt after source changes.
///
/// Clones share every piece of server state. The HTTP transport clones one
/// server per request, so index-supervisor cancellation keys off the last
/// clone's drop, never each clone's.
#[derive(Clone, Debug)]
pub struct RiftMcp {
    root: PathBuf,
    identity: ProductIdentity,
    limits: WorkspaceIndexLimits,
    published: Arc<RwLock<IndexState>>,
    validation: Arc<IndexValidation>,
    /// Cancels the index supervisor when the last clone drops. The
    /// supervisor task and the watcher hold [`IndexValidation`] directly,
    /// never this guard, so the guard's drop is what ends them.
    #[expect(dead_code, reason = "held for its cancel-on-last-drop effect")]
    supervisor_cancellation: Arc<tokio_util::sync::DropGuard>,
    blocking: BlockingExecutor,
    /// The workspace's search index, opened before startup succeeds.
    search_index: Arc<SearchIndex>,
    /// The shares the identifier and full-text rankings fuse under, as
    /// `[search.ranking]` set them.
    ranking_weights: RankingWeights,
    /// The bounds one `pattern` search runs under, as the `[search]` table set them.
    pattern_bounds: PatternBounds,
    /// Lazy global package client, replaced when accepted settings or credentials change.
    global: Arc<GlobalState>,
    /// A rebuild commits through the lexical lane before its snapshot becomes current.
    lexical: LexicalLane,
    engines: Arc<EngineHold>,
    /// The last request-time capture's stats and digests: the next capture reads only the
    /// paths whose stat moved since.
    last_capture: Arc<std::sync::Mutex<RequestCapture>>,
    /// The authorized requests in flight, which the history task waits on before a batch
    /// and the HTTP transport counts.
    activity: Arc<IdleTracker>,
    /// The history lane, absent when `[providers.history]` is off, the workspace has no
    /// repository, or no folder takes the store; symbol history then walks git per
    /// request.
    history: Option<HistoryLane>,
    /// The capture a test forces in place of reading the tree, so every retry arm of the
    /// bounded reconciliation loop is reached without racing filesystem events.
    #[cfg(test)]
    forced_capture: ForcedCapture,
    tool_router: ToolRouter<Self>,
    local_views: Arc<std::sync::OnceLock<rift_server::LocalSymbolViews>>,
    candidate_responses: Arc<candidates::CandidateResponses>,
}

/// The search tier one server opens at startup: the index and the lanes over it.
struct SearchTier {
    search_index: Arc<SearchIndex>,
    ranking_weights: RankingWeights,
    pattern_bounds: PatternBounds,
    lexical: LexicalLane,
    population: PopulationLane,
}

struct AssembleOptions {
    owner: rift_protocol::identity::SymbolNamespace,
    storage: Option<WorkspaceStorage>,
    checkout: BuildCheckout,
    history_gate: Option<AnalysisGate>,
    blocking: Option<BlockingExecutor>,
    one_shot: bool,
    /// The other checkouts of the repository the serving process serves.
    peers: Option<crate::peers::PeerIndexes>,
}

/// One server built and not yet supervised: the watcher, the invalidations it feeds, and
/// the supervisor's context, held apart from the server until [`Self::supervised`] starts
/// the task that consumes them.
struct AssembledServer {
    server: RiftMcp,
    watcher: notify::RecommendedWatcher,
    invalidations: tokio::sync::mpsc::Receiver<()>,
    context: IndexSupervisorContext,
}

impl AssembledServer {
    /// Starts the index supervisor over the held parts and returns the serving server.
    async fn supervised(self) -> RiftMcp {
        tokio::spawn(sample_preparation(
            Arc::clone(&self.server.published),
            Arc::clone(&self.server.validation),
        ));
        let task = tokio::spawn(run_index_supervisor(
            self.watcher,
            self.invalidations,
            self.context,
        ));
        let mut held = self.server.validation.task.lock().await;
        *held = Some(task);
        drop(held);
        self.server
    }
}

/// Adds the live preparation file count to the server's rate window each
/// [`SAMPLE_INTERVAL`] while a preparation is current, so one status request reads a rate.
/// Ends with the server's cancellation.
async fn sample_preparation(published: Arc<RwLock<IndexState>>, validation: Arc<IndexValidation>) {
    let mut tick = tokio::time::interval(crate::validation::SAMPLE_INTERVAL);
    loop {
        tokio::select! {
            () = validation.cancellation.cancelled() => return,
            _ = tick.tick() => {}
        }
        let (current, _) = read_published(&published).await.snapshot();
        if let Some(preparation) = current.preparation.as_ref() {
            preparation.live_status(
                &mut validation
                    .preparation_rate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                std::time::Instant::now(),
            );
        }
    }
}

#[tool_router(router = declared_tool_router, vis = "pub(crate)")]
impl RiftMcp {
    /// Starts a server with an empty workspace publication, applying the
    /// accepted `rift.toml`'s `[source]` policy to background preparation and its
    /// `[server]` table to the blocking pool. While `rift.toml` is invalid,
    /// the index still prepares under the default policies; every
    /// request then fails as `configuration_invalid` until the file is
    /// fixed.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the root, configuration bounds, or runtime cannot be opened.
    /// Discovery and analysis failures are recorded by the background supervisor.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future discards construction. An accepted blocking scan
    /// finishes in the bounded executor before releasing its capacity permit.
    ///
    /// The server names itself as [`BuildCheckout::Unversioned`]: no binary's
    /// build script recorded a checkout for a server built in-process.
    pub async fn build(root: &Path, limits: WorkspaceIndexLimits) -> Result<Self, RiftError> {
        Self::build_at(
            absolute_root(root)?,
            limits,
            None,
            BuildCheckout::Unversioned,
        )
        .await
    }

    /// Builds an independent server with its local owner fixed before allocation.
    pub(crate) async fn build_with_storage_for_owner(
        (root, owner): (&Path, rift_protocol::identity::SymbolNamespace),
        limits: WorkspaceIndexLimits,
        storage: WorkspaceStorage,
        checkout: BuildCheckout,
    ) -> Result<Self, RiftError> {
        let assembled = Self::assemble_with_executor(
            absolute_root(root)?,
            limits,
            workspace_watcher,
            LexicalLane::spawn,
            AssembleOptions {
                owner,
                storage: Some(storage),
                checkout,
                history_gate: None,
                blocking: None,
                one_shot: false,
                peers: None,
            },
        )
        .await?;
        Ok(assembled.supervised().await)
    }

    /// Builds one workspace with a worker pool shared by its serving process, beside the
    /// other checkouts of its repository that process serves.
    pub(crate) async fn build_with_storage_and_executor(
        root: &Path,
        limits: WorkspaceIndexLimits,
        storage: WorkspaceStorage,
        checkout: BuildCheckout,
        (blocking, peers): (BlockingExecutor, crate::peers::PeerIndexes),
    ) -> Result<Self, RiftError> {
        let assembled = Self::assemble_with_executor(
            absolute_root(root)?,
            limits,
            workspace_watcher,
            LexicalLane::spawn,
            AssembleOptions {
                owner: rift_protocol::identity::SymbolNamespace::Local,
                storage: Some(storage),
                checkout,
                history_gate: None,
                blocking: Some(blocking),
                one_shot: false,
                peers: Some(peers),
            },
        )
        .await?;
        Ok(assembled.supervised().await)
    }

    async fn resolve_storage(
        root: &Path,
        storage: Option<WorkspaceStorage>,
    ) -> Result<WorkspaceStorage, RiftError> {
        match storage {
            Some(storage) => Ok(storage),
            None => WorkspaceStorage::open(root).await,
        }
    }

    /// Accepts startup configuration without blocking the serving runtime.
    async fn startup_configuration(root: &Path) -> Result<ConfigurationState, RiftError> {
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || ConfigurationState::accept(&root))
            .await
            .map_err(|error| {
                errors::server::read_task()
                    .operation("configuration acceptance")
                    .detail(error.to_string())
                    .error()
            })
    }

    /// Builds from one resolved root and its process-owned storage.
    async fn build_at(
        root: PathBuf,
        limits: WorkspaceIndexLimits,
        storage: Option<WorkspaceStorage>,
        checkout: BuildCheckout,
    ) -> Result<Self, RiftError> {
        let assembled = Self::assemble(
            root,
            limits,
            storage,
            checkout,
            workspace_watcher,
            LexicalLane::spawn,
            None,
        )
        .await?;
        Ok(assembled.supervised().await)
    }

    /// Builds every part of one server except its index supervisor task, with the watcher
    /// `watch` starts over the root and the lexical lane `spawn_lexical` opens over the
    /// search index. The server names the build `checkout` describes, and the lexical lane
    /// keys the rows it derives on that build's product version.
    ///
    /// [`AssembledServer::supervised`] starts the supervisor. A test that drives the
    /// published state itself holds the parts instead and watches no path, and one that
    /// gates the lexical store spawns the lane over that store.
    async fn assemble(
        root: PathBuf,
        limits: WorkspaceIndexLimits,
        storage: Option<WorkspaceStorage>,
        checkout: BuildCheckout,
        watch: impl WatchWorkspace,
        spawn_lexical: impl FnOnce(
            Arc<SearchIndex>,
            BlockingExecutor,
            CancellationToken,
            Arc<str>,
        ) -> LexicalLane,
        history_gate: Option<AnalysisGate>,
    ) -> Result<AssembledServer, RiftError> {
        Self::assemble_with_executor(
            root,
            limits,
            watch,
            spawn_lexical,
            AssembleOptions {
                owner: rift_protocol::identity::SymbolNamespace::Local,
                storage,
                checkout,
                history_gate,
                blocking: None,
                one_shot: false,
                peers: None,
            },
        )
        .await
    }

    /// Builds one workspace with the executor shared by its serving process, when supplied.
    #[expect(
        clippy::too_many_lines,
        reason = "startup validation and resource publication must stay ordered"
    )]
    async fn assemble_with_executor(
        root: PathBuf,
        limits: WorkspaceIndexLimits,
        watch: impl WatchWorkspace,
        spawn_lexical: impl FnOnce(
            Arc<SearchIndex>,
            BlockingExecutor,
            CancellationToken,
            Arc<str>,
        ) -> LexicalLane,
        options: AssembleOptions,
    ) -> Result<AssembledServer, RiftError> {
        let state_directory = crate::storage::workspace_state_directory(&root, &options.owner)?;
        if let Some(storage) = &options.storage {
            storage.validate_owner(&root, &options.owner)?;
        }
        let identity = crate::identity::product_identity(options.checkout)
            .await
            .map_err(|error| {
                errors::server::read_task()
                    .operation("product identity")
                    .detail(error.to_string())
                    .error()
            })?;
        let analyzer_revision: Arc<str> = Arc::from(rift_analysis::analyzer_digest());
        let startup_configuration = Self::startup_configuration(&root).await?;
        let mut blocking = match options.blocking {
            Some(blocking) => blocking,
            None => {
                BlockingExecutor::for_configuration(&startup_configuration.server_configuration())?
            }
        };
        // Every assembled server resolves workspace storage, and a Git workspace's index
        // lives in the repository store, so reads and publications share one repository cache.
        {
            let repository_root = root.clone();
            let content_cache = blocking.content_cache();
            blocking.content_cache = blocking
                .run("repository index open", move || {
                    content_cache.for_workspace(&repository_root)
                })
                .await?;
        }
        let files_max = startup_configuration.index_limits(limits)?.files_max();
        let (validation, invalidations) = if options.one_shot {
            IndexValidation::new_for_sync(files_max)
        } else {
            IndexValidation::new(files_max)
        };
        let watcher = Self::start_watcher(&root, &validation, &blocking, watch).await?;
        let published = Self::empty_publication(
            &root,
            &options.owner,
            limits,
            &startup_configuration,
            &validation,
            &blocking,
        )
        .await?;
        // The empty index validates the root before opening workspace storage.
        // A serving process supplies the owner it opened for foreground log
        // capture; that path creates `.rift` only below an already-existing root.
        let storage = Self::resolve_storage(&root, options.storage).await?;
        let (activity, history) = if options.one_shot {
            (Arc::new(IdleTracker::new()), None)
        } else {
            Self::open_history_tier(
                &root,
                &options.owner,
                &startup_configuration,
                &analyzer_revision,
                validation.cancellation.clone(),
                options.history_gate,
            )
            .await
        };
        let SearchTier {
            search_index,
            ranking_weights,
            pattern_bounds,
            lexical,
            population,
        } = Self::open_search_tier(
            &startup_configuration,
            &storage,
            &validation,
            &published,
            LexicalWrite::Hold,
            |index, cancellation| {
                let lane = spawn_lexical(index, blocking.clone(), cancellation, analyzer_revision);
                lane.record_counts_in(state_directory, storage.election());
                lane
            },
        );
        let local_views = Arc::new(std::sync::OnceLock::from(
            rift_server::LocalSymbolViews::new(crate::http::token_entropy("captured view key")?),
        ));
        validation.feed_local_views(Arc::clone(&local_views), &published);
        let published = Arc::new(RwLock::new(IndexState {
            current: published,
            failure: None,
        }));
        let mut context = index_supervisor_context(
            &root,
            limits,
            &published,
            &validation,
            &blocking,
            &population,
            &lexical,
        );
        if let Some(peers) = options.peers {
            peers.serve(&root, &published);
            context.peers = Some(peers);
        }
        let supervisor_cancellation = Arc::new(validation.cancellation.clone().drop_guard());
        let (definitions, bindings) = startup_configuration.lsp_runtime_configuration();
        let engines = Arc::new(EngineHold::new(root.clone(), definitions, bindings));
        validation.feed_engines(Arc::clone(&engines));
        let server = Self {
            root: root.clone(),
            identity,
            limits,
            published,
            validation,
            supervisor_cancellation,
            blocking,
            search_index,
            ranking_weights,
            pattern_bounds,
            global: Arc::new(GlobalState::for_root(&root)),
            lexical,
            engines,
            last_capture: Arc::default(),
            activity,
            history,
            #[cfg(test)]
            forced_capture: ForcedCapture::default(),
            tool_router: Self::tool_router(),
            local_views,
            candidate_responses: Arc::default(),
        };
        Ok(AssembledServer {
            server,
            watcher,
            invalidations,
            context,
        })
    }

    /// Creates the first publication without walking source files, then gives preparation
    /// ownership to the supervisor. The blocking pool owns root and provider validation.
    async fn empty_publication(
        root: &Path,
        owner: &rift_protocol::identity::SymbolNamespace,
        limits: WorkspaceIndexLimits,
        configuration: &ConfigurationState,
        validation: &IndexValidation,
        blocking: &BlockingExecutor,
    ) -> Result<Arc<PublishedWorkspace>, RiftError> {
        let root = root.to_path_buf();
        let owner = owner.clone();
        let configuration = configuration.clone();
        let epoch = validation.observed_epoch();
        let content_cache = blocking.content_cache();
        let (published, preparation) = blocking
            .run("empty workspace publication", move || {
                crate::validation::empty_workspace_preparation_with_owner(
                    (&root, &owner),
                    limits,
                    configuration,
                    epoch,
                    &content_cache,
                )
            })
            .await?;
        validation.prepare_initial(preparation);
        Ok(published)
    }

    /// Opens the history tier: the authorized requests in flight, which every transport
    /// counts, and the history lane that waits on them before each batch.
    async fn open_history_tier(
        root: &Path,
        owner: &rift_protocol::identity::SymbolNamespace,
        configuration: &ConfigurationState,
        analyzer_revision: &str,
        cancellation: CancellationToken,
        gate: Option<AnalysisGate>,
    ) -> (Arc<IdleTracker>, Option<HistoryLane>) {
        let activity = Arc::new(IdleTracker::new());
        let task = (Arc::clone(&activity), cancellation, gate);
        let history =
            HistoryLane::start_with_owner((root, owner), configuration, analyzer_revision, task)
                .await;
        (activity, history)
    }

    /// Starts the filesystem watcher `watch` creates over `root`, on the worker pool.
    async fn start_watcher(
        root: &Path,
        validation: &Arc<IndexValidation>,
        blocking: &BlockingExecutor,
        watch: impl WatchWorkspace,
    ) -> Result<notify::RecommendedWatcher, RiftError> {
        let watch_root = root.to_path_buf();
        let watch_validation = Arc::clone(validation);
        rift_tracing::info_span!(
            "index.watch",
            component = "index",
            operation = "watch.setup"
        )
        .instrument(blocking.run("workspace watch setup", move || {
            watch(&watch_root, &watch_validation)
        }))
        .await
    }

    /// Opens the search tier over `storage` and hands the lexical lane the initial write.
    ///
    /// Nothing here waits for a pass. The lexical lane commits the initial unit set behind
    /// the first answers, and a `search` that arrives before that transaction lands is told
    /// so and answers from identifier matching; awaiting the commit here held every first
    /// request on a large workspace until a transaction of every unit ended.
    fn open_search_tier(
        startup_configuration: &ConfigurationState,
        storage: &WorkspaceStorage,
        validation: &IndexValidation,
        published: &Arc<PublishedWorkspace>,
        lexical_write: LexicalWrite,
        spawn_lexical: impl FnOnce(Arc<SearchIndex>, CancellationToken) -> LexicalLane,
    ) -> SearchTier {
        let search_configuration = startup_configuration.search_configuration();
        let search_index = open_search_index(storage, lexical_index_limits(&search_configuration));
        let lexical = spawn_lexical(Arc::clone(&search_index), validation.cancellation.clone());
        lexical.request(lexical_write, Arc::clone(published));
        let population =
            PopulationLane::spawn(validation.cancellation.clone(), validation.serves_reads);
        if published.preparation.is_none() {
            population.request(Arc::clone(published));
        }
        SearchTier {
            search_index,
            ranking_weights: ranking_weights(&search_configuration),
            pattern_bounds: PatternBounds::from(&search_configuration),
            lexical,
            population,
        }
    }

    /// Reads publication progress without capturing files or scheduling a rebuild.
    ///
    /// The file count is the preparation's live count, and the request adds it to the
    /// server's rate window, which [`sample_preparation`] also feeds each second.
    pub(crate) async fn index_status(&self) -> rift_protocol::lock::ServerIndexStatus {
        use rift_protocol::lock::IndexPhase;
        let (current, failure) = read_published(&self.published).await.snapshot();
        let preparation = current.preparation.as_ref();
        let observed = self.validation.observed_epoch();
        let failed = failure.is_some_and(|(epoch, _)| epoch == observed);
        let committing = matches!(
            self.lexical
                .commit_report(current.reads.tree_revision())
                .state,
            LexicalCommitState::Committing
        );
        let rebuilding = !failed && current.epoch != observed;
        let live = preparation.filter(|_| !failed).map(|preparation| {
            preparation.live_status(
                &mut self
                    .validation
                    .preparation_rate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                std::time::Instant::now(),
            )
        });
        let phase = live
            .map(|live| live.phase)
            .or_else(|| (committing || rebuilding).then_some(IndexPhase::Publishing));
        let rate = live.and_then(|live| live.rate);
        rift_protocol::lock::ServerIndexStatus {
            indexing: committing || rebuilding || live.is_some(),
            prepared: live.map(|live| live.files),
            total: live.and_then(|live| live.total),
            step: None,
            phase,
            files_per_second: rate.map(|rate| rate.files_per_second),
            remaining_seconds: rate.and_then(|rate| rate.remaining_seconds),
            symbols: live.and_then(|live| live.symbols),
            edges: live.and_then(|live| live.edges),
        }
    }

    /// Exact identity advertised by this server.
    #[must_use]
    pub(crate) fn product_identity(&self) -> &ProductIdentity {
        &self.identity
    }

    pub(crate) fn search_index_handle(&self) -> Arc<SearchIndex> {
        Arc::clone(&self.search_index)
    }

    /// The authorized requests in flight, which the HTTP transport counts and the
    /// history task waits on.
    pub(crate) fn request_activity(&self) -> Arc<IdleTracker> {
        Arc::clone(&self.activity)
    }

    /// Returns owned supervisor shutdown access for transport adapters.
    pub(crate) fn index_supervisor(&self) -> IndexSupervisor {
        IndexSupervisor {
            validation: Arc::clone(&self.validation),
        }
    }

    /// The `[server]` table from the currently published acceptance, or the
    /// default table while `rift.toml` is invalid.
    pub(crate) async fn server_configuration(&self) -> ServerConfiguration {
        read_published(&self.published)
            .await
            .current
            .configuration
            .server_configuration()
    }

    /// Sends a feedback report over HTTPS to the Rift intake, which collects and aggregates
    /// reports. The server sends the caller's text and any diagnostic fields named in `include`.
    /// The caller MUST omit secrets, personal data, and private source material. Before including
    /// an exact excerpt from the conversation, the caller MUST show the user that excerpt and get
    /// approval to send it in this report.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = false,
        open_world_hint = true
    ))]
    async fn feedback(
        &self,
        Parameters(params): Parameters<rift_protocol::feedback::FeedbackParams>,
    ) -> Result<Json<rift_protocol::feedback::FeedbackResult>, ToolFailure> {
        crate::feedback::submit(params)
            .await
            .map(Json)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Submit))
    }

    /// Reads one logical symbol by its canonical `fqdn`, or each symbol of a list of FQDNs, and
    /// reports the selected `revision`. The answer holds one entry per FQDN, in request order.
    /// `page` selects declarations at that revision. Documentation and declaration source are
    /// selected by default. `include` adds sections and `exclude` removes them. A complete miss
    /// returns no content. An unavailable selection returns its typed cause. Use `search` to
    /// discover FQDNs and `facets` to read syntax structure.
    #[tool]
    async fn symbols(
        &self,
        Parameters(params): Parameters<rift_protocol::mcp_symbol::SymbolsParams>,
        extensions: rmcp::model::Extensions,
    ) -> Result<Json<rift_protocol::mcp_symbol::SymbolsResult>, ToolFailure> {
        let result = Box::pin(self.read_symbols(params)).await;
        if let Err(ToolFailure::Registered(failure, _)) = &result
            && let Some(operation) = extensions.get::<rift_tracing::Span>()
        {
            operation.record("error.type", failure.registered().slug().as_str());
        }
        result
    }

    /// Reads the known edges of one symbol by its canonical `fqdn`, or of each symbol of a list
    /// of FQDNs, and reports the `revision` each was read at. The answer holds one entry per
    /// FQDN in request order. Each edge names its `direction` (`in` or `out`), its `kind`, and the
    /// symbol at its other end. Use `symbols` to read a symbol's declarations and `search` for
    /// walks over several edges.
    #[tool]
    async fn edges(
        &self,
        Parameters(params): Parameters<rift_protocol::mcp_edges::EdgesParams>,
    ) -> Result<Json<rift_protocol::mcp_edges::EdgesResult>, ToolFailure> {
        Box::pin(self.read_edges(params)).await
    }

    /// Reads the flows from the symbol `from` to the symbol `to`: the paths of call edges that
    /// lead from one to the other, shortest first, each listing its steps in call order. The
    /// walk is the one `SERVICE :flows` runs, seeded with the pair. Both symbols belong to one
    /// owner. Use `edges` for the direct edges of one symbol.
    #[tool]
    async fn flows(
        &self,
        Parameters(params): Parameters<rift_protocol::mcp_flows::FlowsToolParams>,
    ) -> Result<Json<rift_protocol::mcp_flows::FlowsResult>, ToolFailure> {
        Box::pin(self.read_flows(params.into())).await
    }

    /// The search tool allows you to query the codebase and find relevant symbols, facets, edges
    /// and flows between them. Search supports queries in SPARQL language, and follows the
    /// [SPARQL 1.2](https://www.w3.org/TR/sparql12-query/) specification.
    /// In `SERVICE :search`, `:paths "src/**"` selects one include glob, equivalent to
    /// `:paths '{"include":["src/**"]}'^^rdf:JSON`. The `rdf:JSON` form accepts `include` and
    /// `exclude` lists for several globs.
    ///
    /// A query over the captured inventory answers from partly covered facts. A query whose
    /// answer needs every fact answers `unavailable` with `insufficient_coverage` when the
    /// selected coverage cannot establish that answer. A bound ends the answer with the rows
    /// it reached. The server records read warnings and bounds in its logs.
    #[tool(name = "search")]
    async fn search_query(
        &self,
        Parameters(params): Parameters<rift_protocol::query::QueryParams>,
    ) -> Result<Json<crate::output::QueryOutput>, ToolFailure> {
        Box::pin(self.graph_query(params)).await
    }

    async fn search(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<Json<rift_protocol::search_read::SearchReadResult>, ToolFailure> {
        if let Some(captured) = self.captured_query(&params, false).await? {
            return Ok(Json(captured));
        }
        self.search_result(params).await.map(|(Json(answer), _)| {
            Json(rift_protocol::search_read::SearchReadResult::Results(
                Box::new(answer),
            ))
        })
    }

    async fn graph_search(
        &self,
        params: SearchParams,
    ) -> Result<rift_protocol::search_read::SearchReadResult, ToolFailure> {
        use rift_protocol::search_read::SearchReadResult;

        if let Some(captured) = self.captured_query(&params, true).await? {
            return Ok(captured);
        }
        let current = params.view.is_none() && params.revision.is_none();
        let (Json(page), lexical_commit_pending) = self.search_result(params).await?;
        if current && lexical_commit_pending {
            return Ok(SearchReadResult::Unavailable(
                rift_protocol::search_read::SearchUnavailable::Unavailable {
                    reason: rift_protocol::symbol_read::SymbolUnavailableReason::IndexPreparing,
                    view: page.view,
                    warnings: page.warnings,
                },
            ));
        }
        Ok(SearchReadResult::Results(Box::new(page)))
    }

    async fn search_retrieval_call(
        &self,
        request: CallToolRequestParams,
    ) -> Result<CallToolResponse, ErrorData> {
        let params: SearchParams =
            match serde_json::from_value(request.arguments.unwrap_or_default().into()) {
                Ok(params) => params,
                Err(source) => {
                    return errors::mcp::parameter_invalid()
                        .tool("search")
                        .field("arguments")
                        .accepted(source.to_string())
                        .mcp()
                        .tool_failure(wire::ErrorPhase::Read)
                        .into_call_tool_result();
                }
            };
        let current = params.view.is_none() && params.revision.is_none();
        match self.search(Parameters(params)).await {
            Ok(answer) => {
                use rift_protocol::search_read::SearchReadResult;
                let coverage = match &answer.0 {
                    SearchReadResult::Results(page) => {
                        candidates::retrieval_coverage_for(page.warnings.iter(), current)
                    }
                    SearchReadResult::Unavailable(_) => None,
                };
                let mut response = answer.into_call_tool_result()?;
                if let CallToolResponse::Complete(result) = &mut response {
                    candidates::set_retrieval_coverage(result, coverage);
                }
                Ok(response)
            }
            Err(failure) => failure.into_call_tool_result(),
        }
    }

    async fn search_result(
        &self,
        params: SearchParams,
    ) -> Result<(Json<SearchResult>, bool), ToolFailure> {
        if params.target == rift_protocol::read::SearchParamsTarget::Commit {
            return self
                .commit_search(params)
                .await
                .map(|answer| (answer, false));
        }
        if let Some(change) = params.change.clone() {
            return self
                .change_search(params, change)
                .await
                .map(|answer| (answer, false));
        }
        let Some(git) = params.revision.as_ref().and_then(Revision::git_revision) else {
            return rift_tracing::traced!(
                component = "search",
                operation = "search.request",
                async move { self.current_tree_search(params).await }
            )
            .await;
        };
        // The search index only ever holds the current tree, so a revision-addressed
        // search never consults it.
        self.read_at(Some(git), move |reads| {
            reads.search(&params, &StoreAnswer::identifier_only())
        })
        .await
        .map(|answer| (answer, false))
    }

    /// Answers a commit search from the history store the server opened, behind the
    /// acceptance gate every request passes. The answer reads no published tree, so it
    /// carries no `stale_index`.
    async fn commit_search(&self, params: SearchParams) -> Result<Json<SearchResult>, ToolFailure> {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_for_revisions(wire::ErrorPhase::Read, deadline)
            .await?;
        resolved
            .published
            .configuration
            .accepted_for_tool(wire::ErrorPhase::Read)?;
        let reads = Arc::clone(&resolved.published.reads);
        if let Some(history) = &self.history {
            reads.attach_history_store(history.stored());
        }
        self.blocking
            .run("commit search", move || reads.search_commits(&params))
            .await
            .map(Json)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))
    }

    /// Compares the committed revision `change` names against another revision or the
    /// working tree, and answers the declarations the two sides hold differently.
    ///
    /// A committed side is read from the workspace's git objects with no checkout, under
    /// the same `[source]` policy and bounds a revision read applies, and
    /// `[providers.history] enabled = false` refuses the comparison the same way. The
    /// working-tree side is the current publication's index, resolved once here, and the
    /// answer carries `stale_index` when that publication is served in spite of a
    /// recorded rebuild failure, as any current-tree read does. The search index never
    /// takes part.
    async fn change_search(
        &self,
        params: SearchParams,
        change: rift_protocol::read::SearchChange,
    ) -> Result<Json<SearchResult>, ToolFailure> {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_for_revisions(wire::ErrorPhase::Read, deadline)
            .await?;
        // A committed head reads no publication, so only the working tree answers for the
        // publication's lag or a Git workspace's refusal of it.
        if matches!(change.head, rift_protocol::read::ChangeHead::Tree(_))
            && let Some(refusal) = &resolved.current_tree_refusal
        {
            return refusal
                .as_ref()
                .mcp()
                .tool_failure(wire::ErrorPhase::Read)
                .fail();
        }
        let revision_read = self.revision_read(&resolved.published)?;
        let RevisionRead {
            root,
            limits,
            visibility,
            text_inclusion,
            languages,
            history: _,
        } = revision_read;
        let stale = match &change.head {
            rift_protocol::read::ChangeHead::Tree(_) => resolved.stale.clone(),
            rift_protocol::read::ChangeHead::Revision(_) => None,
        };
        let current = Arc::clone(&resolved.published.reads);
        let mut answer = self
            .blocking
            .run("revision comparison read", move || {
                rift_server::search_change(
                    &root,
                    &params,
                    &change,
                    &current,
                    limits,
                    &visibility,
                    (&text_inclusion, &languages),
                )
            })
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        answer.warnings.extend(stale);
        Ok(Json(answer))
    }

    /// Ranks and reads one current-tree search against one publication.
    ///
    /// The store answers only for the tree it was stamped with, so a store that has moved
    /// past the captured publication ends this attempt rather than ranking rows the answer
    /// cannot place. The next attempt captures the publication the store already holds, and
    /// the bound is the same one `reconcile_workspace` applies to a tree that keeps moving.
    /// The publication and reference waits spend one [`RequestDeadline`], taken once
    /// from `[server] readiness_timeout`. Recapturing a publication does not grant a new
    /// budget.
    ///
    /// A request whose attempts or whose deadline are spent answers from the publication
    /// it holds, with the ranked tier reported unavailable. Capturing the publication the
    /// store holds is what the attempts already try and cannot reach while rebuilds keep
    /// landing: the lexical lane stamps the store as each candidate publishes,
    /// `published_workspace` resolves the publication separately, and under back-to-back
    /// rebuilds the second trails the first every time the pair is read. `ReadService::search` answers identifier
    /// matching from the publication itself, so an answer without a ranking is still one
    /// snapshot's own rows; the ranked lane contributes the ordering alone, and its
    /// absence is what the warning states.
    async fn current_tree_search(
        &self,
        params: SearchParams,
    ) -> Result<(Json<SearchResult>, bool), ToolFailure> {
        let (resolved, ranking, references, deadline) = self.current_search_inputs(&params).await?;
        let lexical_commit_pending = ranking.lexical_commit_pending;
        self.route_current_tree_search(
            resolved,
            params,
            ranking.answer,
            ranking.warnings,
            references,
            deadline,
        )
        .await
        .map(|answer| (answer, lexical_commit_pending))
    }

    async fn current_search_inputs(
        &self,
        params: &SearchParams,
    ) -> Result<
        (
            ResolvedWorkspace,
            SearchRanking,
            EngineReferences,
            RequestDeadline,
        ),
        ToolFailure,
    > {
        let deadline = self.request_deadline().await;
        let mut resolved = self.search_workspace(params, deadline).await?;
        let mut ranking = self.ranking(params, &resolved.published).await?;
        for _retry in 1..INDEX_CAPTURE_ATTEMPTS_MAX {
            // A spent deadline ends the retries before a landed ranking does: another
            // capture has nothing left to wait with, so it would only refuse.
            if deadline.is_spent() || ranking.is_some() {
                break;
            }
            resolved = self.search_workspace(params, deadline).await?;
            ranking = self.ranking(params, &resolved.published).await?;
        }
        let requested = params;
        let (resolved, ranking, mut references) = tokio::time::timeout_at(
            deadline.at(),
            Box::pin(rift_tracing::traced!(
                component = "search",
                operation = "search.references",
                async move {
                    rift_tracing::debug!("search references started");
                    self.current_tree_references(resolved, ranking, requested, deadline)
                        .await
                }
            )),
        )
        .await
        .map_err(|_| {
            errors::server::read_unavailable()
                .operation("engine references")
                .detail("request deadline exceeded")
                .mcp()
                .tool_failure(wire::ErrorPhase::Read)
        })??;
        let callee_warnings = self
            .name_package_callees(&resolved, &mut references, deadline)
            .await;
        let mut ranking = ranking.unwrap_or_else(|| {
            SearchRanking::unavailable(
                "the lexical index is stamped for a publication newer than the one this \
                 request captured, and the workspace kept publishing across the bounded \
                 attempts, so the answer was ranked by identifier matching alone; resend \
                 the request once the rebuilds settle",
                self.ranking_weights,
            )
        });
        ranking.warnings.extend(callee_warnings);
        Ok((resolved, ranking, references, deadline))
    }

    /// Routes one current-tree search: the project hits come from the published snapshot,
    /// and a `query` whose `scope` reaches packages adds the global index's package hits,
    /// ordered together, for the snapshot's dependency context with the request's
    /// `packages` applied. A route the global API did not answer, or a remote read that
    /// failed, leaves the project hits alone with the typed global warning.
    ///
    /// The page arguments are accepted and the project side reads first, so a search the
    /// server refuses spends no global request.
    async fn route_current_tree_search(
        &self,
        resolved: ResolvedWorkspace,
        params: SearchParams,
        answer: StoreAnswer,
        warnings: Vec<ReadWarning>,
        references: EngineReferences,
        deadline: RequestDeadline,
    ) -> Result<Json<SearchResult>, ToolFailure> {
        let references = Arc::new(references);
        if params.pattern.is_some() && !params.scope.is_project() {
            return self
                .route_pattern_search(resolved, params, answer, warnings, references, deadline)
                .await;
        }
        let parsed = params
            .query
            .as_deref()
            .and_then(|query| ParsedQuery::parse(query).ok());
        let remote_query = (params.target != rift_protocol::read::SearchParamsTarget::File)
            .then_some(parsed)
            .flatten();
        let (Some(parsed), false) = (remote_query, params.scope.is_project()) else {
            let mut answer = self
                .current_tree_search_selected(&resolved, params, answer, references)
                .await?;
            answer.0.warnings.extend(warnings);
            return Ok(answer);
        };

        let limit = rift_server::search_page_limit(&params)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;

        let mut collected = params.clone();
        collected.max_results = Some(rift_protocol::read::PAGE_LIMIT_MAX);
        collected.page = 1;
        let mut local = self
            .current_tree_search_selected(&resolved, collected, answer, references)
            .await?
            .0;
        local.warnings.extend(warnings);
        let configuration = resolved.published.configuration.global_configuration();
        let read_context = ReadContext::accepted(
            &resolved.published.reads,
            &params.scope,
            params.revision.as_ref(),
            &params.packages,
            &configuration.registries,
        )
        .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        let requested = &params;
        let parsed = &parsed;
        let (route, mut remote) = self
            .global_read(
                deadline,
                &configuration,
                &read_context,
                |client, packages| async move {
                    package_search(&client, requested, parsed, &packages).await
                },
            )
            .await;
        let remote_warnings = std::mem::take(&mut remote.warnings);
        let mut answer = merge_search(&params, limit, local, remote)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        answer.warnings.extend(remote_warnings);
        answer.warnings.extend(route.warnings());
        Ok(Json(answer))
    }

    /// Routes one current-tree `pattern` search whose `scope` reaches packages: the
    /// project's matches come from the published snapshot, `global` verifying no project
    /// file, and the package matches from one page of the global API's pattern search. The
    /// page arguments are accepted and the project side reads first, so a pattern the
    /// server refuses spends no global request.
    async fn route_pattern_search(
        &self,
        resolved: ResolvedWorkspace,
        params: SearchParams,
        answer: StoreAnswer,
        warnings: Vec<ReadWarning>,
        references: Arc<EngineReferences>,
        deadline: RequestDeadline,
    ) -> Result<Json<SearchResult>, ToolFailure> {
        let limit = rift_server::search_page_limit(&params)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        let mut collected = params.clone();
        collected.max_results = Some(rift_protocol::read::PAGE_LIMIT_MAX);
        collected.page = 1;
        let mut local = self
            .current_tree_search_selected(&resolved, collected, answer, references)
            .await?
            .0;
        local.warnings.extend(warnings);
        let configuration = resolved.published.configuration.global_configuration();
        let read_context = ReadContext::accepted(
            &resolved.published.reads,
            &params.scope,
            params.revision.as_ref(),
            &params.packages,
            &configuration.registries,
        )
        .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        let requested = &params;
        let (route, remote) = self
            .global_read(deadline, &configuration, &read_context, |client, packages| async move {
                package_patterns(&client, requested, &packages).await
            })
            .await;
        let mut answer = merge_patterns(&params, limit, local, remote);
        answer.warnings.extend(route.warnings());
        Ok(Json(answer))
    }

    /// Resolves the package context and runs `read` over the packages the global API
    /// serves, both inside one MCP request deadline.
    ///
    /// A route the global API did not answer, a route serving no package, a failed read,
    /// and a spent deadline all answer `T::default()`: the read answers project hits alone,
    /// and the route carries the typed warning naming why.
    async fn global_read<T, Read, Answer>(
        &self,
        deadline: RequestDeadline,
        configuration: &rift_protocol::configuration::GlobalConfiguration,
        read_context: &ReadContext<'_>,
        read: Read,
    ) -> (GlobalRoute, T)
    where
        T: Default,
        Read: FnOnce(
            rift_cloud_client::GlobalClient,
            Vec<rift_cloud_client::PackageIdentity>,
        ) -> Answer,
        Answer: std::future::Future<Output = Result<T, RiftError>>,
    {
        let mut route = match tokio::time::timeout_at(
            deadline.at(),
            Box::pin(self.global.route(configuration, read_context)),
        )
        .await
        {
            Ok(route) => route,
            Err(source) => self.global.deadline_exceeded(read_context, source),
        };
        let (Some(client), false) = (route.client.clone(), route.remote_packages.is_empty()) else {
            return (route, T::default());
        };
        let packages = route.remote_packages.clone();
        let answer =
            match tokio::time::timeout_at(deadline.at(), Box::pin(read(client, packages))).await {
                Ok(Ok(answer)) => answer,
                Ok(Err(error)) => {
                    route.discard_remote(&error);
                    T::default()
                }
                Err(source) => {
                    route.discard_remote(
                        &errors::client::request_failed()
                            .operation("global read")
                            .reason("global request deadline elapsed")
                            .source(source)
                            .error(),
                    );
                    T::default()
                }
            };
        (route, answer)
    }

    /// Executes one search against the published snapshot `resolved` captured.
    async fn current_tree_search_selected(
        &self,
        resolved: &ResolvedWorkspace,
        params: SearchParams,
        answer: StoreAnswer,
        references: Arc<EngineReferences>,
    ) -> Result<Json<SearchResult>, ToolFailure> {
        let include_local_preparation = params.scope != SearchScope::Global;
        rift_tracing::traced!(
            component = "search",
            operation = "search.read",
            async move {
                rift_tracing::debug!("search read started");
                self.current_tree_read(resolved, include_local_preparation, move |reads| {
                    reads.search_with_references(&params, &answer, &references)
                })
                .await
            }
        )
        .await
    }

    /// Repeats engine reads against a fresh publication when their captured tree moves.
    ///
    /// The publication waits this recapture makes spend the same [`RequestDeadline`] the
    /// whole request runs under, which the caller also ends the exchange at.
    async fn current_tree_references(
        &self,
        mut resolved: ResolvedWorkspace,
        mut ranking: Option<SearchRanking>,
        params: &SearchParams,
        deadline: RequestDeadline,
    ) -> Result<(ResolvedWorkspace, Option<SearchRanking>, EngineReferences), ToolFailure> {
        for attempt in 0..INDEX_CAPTURE_ATTEMPTS_MAX {
            if let Some(references) = self.engine_references(&resolved, params, deadline).await? {
                return Ok((resolved, ranking, references));
            }
            if attempt + 1 < INDEX_CAPTURE_ATTEMPTS_MAX {
                resolved = self.search_workspace(params, deadline).await?;
                ranking = self.ranking(params, &resolved.published).await?;
            }
        }
        errors::server::read_unavailable()
            .operation("engine references")
            .detail("source or configuration kept changing during the bounded reference reads")
            .mcp()
            .tool_failure(wire::ErrorPhase::Read)
            .fail()
    }

    /// Resolves references against one unchanged current-tree publication.
    ///
    /// `None` asks the caller to capture a fresh publication after source or configuration
    /// movement. A stale publication uses its index and keeps its existing stale warning.
    ///
    /// The request-time capture that resolved `resolved` already matched the tree to the
    /// publication, so the walk starts at once, and one capture after it decides whether
    /// its answer stands: a tree that moved at any point before that capture and stayed
    /// moved fails it, as it would have failed a capture before the walk.
    ///
    /// A walk, in either direction, stops waiting for engine readiness, and abandons a
    /// retry still in flight, early enough for that capture to fit before `deadline`
    /// ([`RequestDeadline::walk_end`]), so a spent wait answers with its warning instead
    /// of reaching the request's own timeout, which refuses the request. A request
    /// refused there keeps the engine session while it reads intact, and the next walk
    /// first closes the document the refused one left open.
    async fn engine_references(
        &self,
        resolved: &ResolvedWorkspace,
        params: &SearchParams,
        deadline: RequestDeadline,
    ) -> Result<Option<EngineReferences>, ToolFailure> {
        if params.traversal.is_none() || resolved.stale.is_some() {
            return Ok(Some(EngineReferences::default()));
        }
        let walk_deadline = deadline.walk_end(resolved.capture_elapsed);
        let engines = self.engine_pool_for(&resolved.published).await;
        if !uses_engine_references(&resolved.published.reads, &engines, params)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?
        {
            return Ok(Some(EngineReferences::default()));
        }
        let roots = self
            .callee_roots(&resolved.published, &engines, params)
            .await?;
        let references = Box::pin(resolve_engine_references(
            &resolved.published.reads,
            &engines,
            params,
            (walk_deadline, &roots),
        ))
        .await
        .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        if self.engine_tree_matches(&resolved.published).await? {
            Ok(Some(references))
        } else {
            Ok(None)
        }
    }

    /// The installed packages an outgoing walk addresses its callees' files through, read
    /// on the worker pool; no package for an incoming walk, which maps into the tree alone.
    async fn callee_roots(
        &self,
        published: &PublishedWorkspace,
        engines: &Arc<EnginePool>,
        params: &SearchParams,
    ) -> Result<CalleeRoots, ToolFailure> {
        let outgoing = params
            .traversal
            .as_ref()
            .is_some_and(|traversal| traversal.direction == TraversalDirection::Out);
        if !outgoing {
            return Ok(CalleeRoots::default());
        }
        let reads = Arc::clone(&published.reads);
        let engines = Arc::clone(engines);
        self.blocking
            .run("callee package roots", move || {
                Ok(CalleeRoots::read(&reads, &engines))
            })
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))
    }

    /// Names the declaration of each callee an outgoing walk found in a package file, in
    /// one global API request per position encoding, and returns the warnings the global
    /// lane carries.
    ///
    /// A callee answered no declaration, one left out of a request past its bounds, and
    /// every callee when `[global] enabled = false` or the global API did not answer, is
    /// counted in `callees_dropped`; the last two carry the global warning naming why.
    async fn name_package_callees(
        &self,
        resolved: &ResolvedWorkspace,
        references: &mut EngineReferences,
        deadline: RequestDeadline,
    ) -> Vec<ReadWarning> {
        if references.package_callees().is_empty() {
            return Vec::new();
        }
        let read_context = ReadContext::snapshot(&resolved.published.reads);
        let configuration = resolved.published.configuration.global_configuration();
        let mut route = match tokio::time::timeout_at(
            deadline.at(),
            Box::pin(self.global.callee_route(
                &configuration,
                &read_context,
                references.package_callees(),
            )),
        )
        .await
        {
            Ok(route) => route,
            Err(source) => self.global.deadline_exceeded(&read_context, source),
        };
        let Some(client) = route.client.clone() else {
            references.drop_package_callees();
            return route.service_warnings();
        };
        let asked = callee_declarations(
            &client,
            references.package_callees(),
            &route.remote_packages,
        );
        match tokio::time::timeout_at(deadline.at(), Box::pin(asked)).await {
            Ok(Ok(named)) => references.name_package_callees(|callee| named.declaration(callee)),
            Ok(Err(error)) => {
                route.discard_remote(&error);
                references.drop_package_callees();
            }
            Err(source) => {
                route.discard_remote(
                    &errors::client::request_failed()
                        .operation("callee declarations")
                        .reason("global request deadline elapsed")
                        .source(source)
                        .error(),
                );
                references.drop_package_callees();
            }
        }
        route.service_warnings()
    }

    /// Whether the captured source and configuration still match the publication.
    async fn engine_tree_matches(
        &self,
        published: &Arc<PublishedWorkspace>,
    ) -> Result<bool, ToolFailure> {
        let (tree, configuration) = self
            .capture_tree(published)
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        Ok(tree.is_current() && configuration == published.configuration.fingerprint)
    }

    /// Runs the search index for one request against `published` - the exact snapshot the
    /// caller also runs `ReadService::search` against, never a separately resolved one.
    ///
    /// Returns nothing when the store has moved past `published`'s tree to a newer
    /// publication, which asks the caller to capture the publication the store already
    /// answers for. Every other outcome ranks: an index the lexical lane is still
    /// committing this tree into, and one that missed a commit warn
    /// `lexical_ranking_unavailable` and leave identifier search to answer alone. A
    /// query-term limit the index refuses surfaces as this request's own `limit_exceeded`
    /// error, never a silent degrade. A `global` scope never consults the index: the ranked
    /// lane serves the project alone, so nothing about it rides that answer.
    async fn ranking(
        &self,
        params: &SearchParams,
        published: &PublishedWorkspace,
    ) -> Result<Option<SearchRanking>, ToolFailure> {
        if params.pattern.is_some() {
            return self.pattern_ranking(params, published).await.map(Some);
        }
        // A global scope never consults the project store: the project answers no hit,
        // and the package hits come from the global index.
        if params.scope == SearchScope::Global {
            return Ok(Some(SearchRanking::without_store(self.ranking_weights)));
        }
        if published.preparation.is_some() {
            return Ok(Some(SearchRanking::unavailable(
                "local files are still being prepared, so the answer was ranked by identifier \
                 matching alone",
                self.ranking_weights,
            )));
        }
        let index = &self.search_index;
        // An absent or empty query is refused by `ReadService::search` itself; warning
        // about a tier that was never consulted would only crowd that refusal.
        let Some(query) = params.query.as_deref().filter(|query| !query.is_empty()) else {
            return Ok(Some(SearchRanking::default()));
        };
        // A query the bounded parser refuses is this request's own `invalid_request`,
        // raised where the read path raises it rather than degraded to no ranking.
        let Ok(parsed) = ParsedQuery::parse(query) else {
            return Ok(Some(SearchRanking::default()));
        };
        let tree_revision = published.reads.tree_revision();
        let path = exact_lexical_path(params);
        let generation = self
            .repository_read(published)
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        // Retained revisions answer the served project alone, for the served tree alone, and
        // only while their share is positive.
        let history = HistoryRead::of(
            params.scope == SearchScope::Local
                && params.revision.is_none()
                && self
                    .ranking_weights
                    .share(rift_ranking::RankingInputKind::History)
                    > 0.0,
        );
        let stored = rift_tracing::traced!(
            component = "search",
            operation = "search.store",
            async move {
                rift_tracing::debug!("search store read started");
                self.store_answer(tree_revision, || {
                    Box::pin(self.read_store(
                        index,
                        tree_revision,
                        &parsed,
                        (path.as_ref(), history),
                        generation.as_ref(),
                    ))
                })
                .await
            }
        )
        .await;
        let (searched, commit) = match stored {
            Ok(stored) => stored,
            Err(StoreReadFailure::ConnectionUnavailable) => {
                return Ok(Some(SearchRanking::unavailable(
                    STORE_CONNECTION_UNAVAILABLE,
                    self.ranking_weights,
                )));
            }
            Err(StoreReadFailure::Refused(refusal)) => return refusal.fail(),
        };
        // A matched store ranks whatever the lane holds; any other answer ranks nothing
        // while a commit is held, running, or owed, and the record says which.
        if !matches!(searched, RevisionScoped::Matched(_)) {
            commit.record_unranked(tree_revision);
        }
        Ok(ranking_of(
            searched,
            tree_revision,
            commit.state,
            self.ranking_weights,
        ))
    }

    async fn repository_read(
        &self,
        published: &PublishedWorkspace,
    ) -> Result<Option<RepositoryRead>, RiftError> {
        let policy = crate::validation::derivation_revision(
            &rift_analysis::analyzer_digest(),
            &published.configuration,
        );
        let reads = Arc::clone(&published.reads);
        self.blocking
            .run("select repository generation", move || {
                reads.repository_generation(&policy)
            })
            .await
    }

    /// The files the trigram index selects for one `pattern` request against `published`,
    /// under the `[search]` pattern bounds.
    ///
    /// The publication holds the text the matcher verifies, so the store only narrows
    /// which files are read: a pattern the read path refuses, one with no prefilter, a
    /// store that handed the read no pooled connection within `[search] busy_timeout`,
    /// and a store that does not hold the captured tree all
    /// leave the read path to verify every held file, and the answer is complete either
    /// way. Nothing waits for a lexical commit in flight or for the lexical lane's trigram
    /// batches: the rows the trigram index lacks ride the selection, and the read path
    /// verifies them, or answers from the rows the index holds and warns
    /// `pattern_index_preparing`. A `global` scope verifies no project file, so the store
    /// is not read.
    async fn pattern_ranking(
        &self,
        params: &SearchParams,
        published: &PublishedWorkspace,
    ) -> Result<SearchRanking, ToolFailure> {
        let answer = StoreAnswer::identifier_only().with_pattern_bounds(self.pattern_bounds);
        if published.preparation.is_some() {
            return Ok(SearchRanking::unranked(answer));
        }
        if params.scope == SearchScope::Global {
            return Ok(SearchRanking::unranked(answer));
        }
        let index = &self.search_index;
        let Ok(Some(pattern)) = rift_server::accepted_pattern(params, self.pattern_bounds) else {
            return Ok(SearchRanking::unranked(answer));
        };
        let Some(prefilter) = pattern.prefilter().cloned() else {
            return Ok(SearchRanking::unranked(answer));
        };
        let line_bound = pattern.is_line_bound();
        let tree_revision = published.reads.tree_revision();
        let rows_max = self.pattern_bounds.candidate_rows_max();
        let generation = self
            .repository_read(published)
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        let scoped = rift_tracing::traced!(
            component = "search",
            operation = "search.pattern",
            async move {
                if let Some(view) = generation {
                    return self
                        .blocking
                        .run("repository trigram query", move || {
                            view.pattern_candidates(&prefilter, line_bound, rows_max)
                        })
                        .await
                        .map(RevisionScoped::Matched);
                }
                index
                    .pattern_candidates(tree_revision, &prefilter, line_bound, rows_max)
                    .await
            }
        )
        .await;
        let selected = match scoped.map_err(StoreReadFailure::from) {
            Ok(RevisionScoped::Matched(candidates)) => Some(candidates),
            Ok(RevisionScoped::OtherRevision(_) | RevisionScoped::NoRevision)
            | Err(StoreReadFailure::ConnectionUnavailable) => None,
            Err(StoreReadFailure::Refused(refusal)) => return refusal.fail(),
        };
        Ok(SearchRanking::unranked(match selected {
            Some(candidates) => answer.with_pattern_candidates(candidates),
            None => answer,
        }))
    }

    /// The store's answer for `tree_revision` in both query phases, read as deep as
    /// [`Self::fetch_limit`].
    ///
    /// The broad phase runs whenever the query has one, before anything knows whether
    /// the precise answer will fill the candidate pool. The read layer fuses first and
    /// uses these only when it comes up short, so a broad hit never displaces a precise
    /// one; what the eager run costs is one more full-text query.
    async fn read_store(
        &self,
        index: &SearchIndex,
        tree_revision: &str,
        query: &ParsedQuery,
        (path, history): (Option<&rift_core::ProjectPath>, HistoryRead),
        generation: Option<&RepositoryRead>,
    ) -> Result<RevisionScoped<PhasedRanking>, StoreReadFailure> {
        // History rows are read on a second connection of the same generation, at the same
        // time as the current reads. Both run on the one blocking executor, so no reader
        // is added.
        let history = async {
            let (HistoryRead::Kept, Some(view)) = (history, generation.cloned()) else {
                return Ok(None);
            };
            let asked = query.clone();
            let path = path.cloned();
            let limit = self.fetch_limit().min(index.lexical_limits().matches_max());
            self.blocking
                .run("repository history query", move || {
                    let Some(snapshot) = view.second()? else {
                        return Ok(None);
                    };
                    let rows = snapshot.search_history(
                        &asked,
                        QueryPhase::Precise,
                        path.as_ref(),
                        limit,
                    )?;
                    // The snapshot stays open only while a hit may still read its text.
                    Ok((!rows.is_empty()).then(|| Box::new((rows, snapshot))))
                })
                .await
                .map_err(StoreReadFailure::from)
        };
        let current = self.read_current(index, tree_revision, query, path, generation);
        let (current, history) = tokio::join!(Box::pin(current), Box::pin(history));
        Ok(match current? {
            RevisionScoped::Matched(mut phased) => {
                phased.history = history?;
                RevisionScoped::Matched(phased)
            }
            other => other,
        })
    }

    /// The served tree's answer in both query phases, and its file row frequencies. The
    /// three reads share one connection and run one after another.
    async fn read_current(
        &self,
        index: &SearchIndex,
        tree_revision: &str,
        query: &ParsedQuery,
        path: Option<&rift_core::ProjectPath>,
        generation: Option<&RepositoryRead>,
    ) -> Result<RevisionScoped<PhasedRanking>, StoreReadFailure> {
        let precise = self
            .run_phase(
                index,
                tree_revision,
                query,
                QueryPhase::Precise,
                (path, generation),
            )
            .await?;
        let RevisionScoped::Matched(precise) = precise else {
            return Ok(match precise {
                RevisionScoped::OtherRevision(stored) => RevisionScoped::OtherRevision(stored),
                _ => RevisionScoped::NoRevision,
            });
        };
        // The precise phase alone can already fill the pool, and the read layer would
        // then never read a widened answer. Asking for one costs a full-text query the
        // answer cannot use.
        let filled = precise.inputs().iter().any(|input| {
            input.order().len() >= usize::try_from(self.fetch_limit()).unwrap_or(usize::MAX)
        });
        let mut lexical_truncated_at = precise.lexical_truncated_at();
        let broad = if query.has_broad_phase() && !filled {
            match self
                .run_phase(
                    index,
                    tree_revision,
                    query,
                    QueryPhase::Broad,
                    (path, generation),
                )
                .await?
            {
                RevisionScoped::Matched(broad) => {
                    if path.is_some() {
                        lexical_truncated_at =
                            lexical_truncated_at.or(broad.lexical_truncated_at());
                    }
                    broad.into_inputs()
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let file_rows = self
            .file_rows(index, tree_revision, query, generation)
            .await?;
        Ok(RevisionScoped::Matched(PhasedRanking {
            lexical_truncated_at,
            precise: precise.into_inputs(),
            broad,
            file_rows,
            history: None,
        }))
    }

    /// The document frequencies of `query`'s terms over the store's file rows, or nothing
    /// for a query carrying no term, or a store that moved past `tree_revision` between
    /// the ranking and this read.
    async fn file_rows(
        &self,
        index: &SearchIndex,
        tree_revision: &str,
        query: &ParsedQuery,
        generation: Option<&RepositoryRead>,
    ) -> Result<Option<FileRowFrequencies>, StoreReadFailure> {
        let terms = BodyTerms::of(query);
        if terms.is_empty() {
            return Ok(None);
        }
        if let Some(view) = generation.cloned() {
            return self
                .blocking
                .run("repository term frequencies", move || {
                    view.lexical_frequencies(&terms)
                })
                .await
                .map(Some)
                .map_err(StoreReadFailure::from);
        }
        let read = index
            .file_row_frequencies(tree_revision, &terms)
            .await
            .map_err(StoreReadFailure::from)?;
        Ok(match read {
            RevisionScoped::Matched(frequencies) => Some(frequencies),
            RevisionScoped::OtherRevision(_) | RevisionScoped::NoRevision => None,
        })
    }

    /// One phase of the store's ranking for `tree_revision`.
    ///
    /// The record this raises carries the query's shape and never its text: the
    /// byte length, how many members the parser kept, whether it narrowed, and
    /// which phase ran. It is a `debug` record, so an operator who wants it
    /// widens the `[logs]` capture filter; the default keeps `info`.
    async fn run_phase(
        &self,
        index: &SearchIndex,
        tree_revision: &str,
        query: &ParsedQuery,
        phase: QueryPhase,
        (path, generation): (Option<&rift_core::ProjectPath>, Option<&RepositoryRead>),
    ) -> Result<RevisionScoped<StoreRanking>, StoreReadFailure> {
        rift_tracing::debug!(
            component = "search",
            operation = "search.rank",
            phase = phase.label(),
            query_bytes = query.source().len(),
            members = query.members().len(),
            narrowed = query.is_narrowed(),
            "ranking the full-text store for one query phase"
        );
        if let Some(view) = generation.cloned() {
            let asked = query.clone();
            let path = path.cloned();
            let limit = self.fetch_limit().min(index.lexical_limits().matches_max());
            let lexical = self
                .blocking
                .run("repository lexical query", move || {
                    view.search_lexical(&asked, phase, path.as_ref(), limit)
                })
                .await
                .map_err(StoreReadFailure::from)?;
            return Ok(RevisionScoped::Matched(SearchIndex::rank_with_lexical(
                query, lexical,
            )));
        }
        index
            .rank_with_path(tree_revision, query, phase, self.fetch_limit(), path)
            .await
            .map_err(StoreReadFailure::from)
    }

    /// Reads the store for `tree_revision` and classifies an unmatched answer using the
    /// lexical lane. A read that saw no stamp during a commit keeps the in-progress report
    /// if the write lands before the lane is observed again. Without a lane, the revision
    /// counts as settled because nothing could commit it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future drops the store read; nothing is written.
    async fn store_answer<Read>(
        &self,
        tree_revision: &str,
        read: impl FnOnce() -> Read,
    ) -> Result<(RevisionScoped<PhasedRanking>, LexicalCommitReport), StoreReadFailure>
    where
        Read: std::future::Future<Output = Result<RevisionScoped<PhasedRanking>, StoreReadFailure>>,
    {
        let lane = &self.lexical;
        let before = lane.commit_report(tree_revision);
        let searched = rift_tracing::traced!(
            component = "search",
            operation = "search.read_store",
            attempt = 1_u8,
            async move { read().await }
        )
        .await?;
        if matches!(searched, RevisionScoped::Matched(_)) {
            return Ok((searched, before));
        }
        let after = lane.commit_report(tree_revision);
        let commit = if matches!(
            (&searched, &before.state, &after.state),
            (
                RevisionScoped::NoRevision,
                LexicalCommitState::Committing,
                LexicalCommitState::Settled
            )
        ) {
            before
        } else {
            after
        };
        Ok((searched, commit))
    }

    /// How deep the search index is read for one request: the same `results_max` bound
    /// `ReadService::search`'s indexed lane already uses, so every lane merges into one
    /// candidate pool bounded once, whatever the requested page size. A request's own
    /// `limit` changes only how that one pool is paged, never how deep it is read.
    fn fetch_limit(&self) -> u32 {
        u32::try_from(self.limits.results_max()).unwrap_or(u32::MAX)
    }

    /// Reads every declaration of `fqdn`, or of each symbol of a list, with its location,
    /// source, and syntax structure. The answer holds one entry per symbol, in request order.
    /// The result includes each declaration's syntax tree.
    /// `page` selects declarations at the revision the answer names.
    /// Use `revision` to read a commit or release, or to pin the served working tree.
    #[tool]
    async fn facets(
        &self,
        Parameters(params): Parameters<rift_protocol::read::FacetsToolParams>,
    ) -> Result<Json<rift_protocol::mcp_facets::FacetsResult>, ToolFailure> {
        use rift_protocol::mcp_facets::{FacetsEntry, FacetsResult};
        use rift_protocol::symbol_read::{SymbolFqdns, SymbolUnavailableReason};

        let params = FacetsParams::from(params);
        let several = params.fqdn.as_slice().len() > 1;
        self.under_one_deadline(Box::pin(async {
            let mut symbols: Vec<Option<FacetsEntry>> = vec![None; params.fqdn.as_slice().len()];
            let lists = self
                .release_lists(
                    "facets",
                    &params.fqdn,
                    params.registry.as_ref(),
                    params.revision.as_ref(),
                )
                .await?;
            for group in lists.iter().flat_map(|lists| &lists.groups) {
                let Some(lists) = &lists else { break };
                let read = Box::pin(candidates::release_group_facets(lists, group, &params));
                match read.await {
                    Ok(facets) => {
                        for ((position, _), facets) in group.ids.iter().zip(facets) {
                            symbols[*position] = Some(facets);
                        }
                    }
                    // In a list of several, a failed global read is the answer of each of its
                    // symbols; the others stand.
                    Err(_) if several => {
                        for (position, id) in &group.ids {
                            symbols[*position] = Some(FacetsEntry::unavailable(
                                id.clone(),
                                SymbolUnavailableReason::ReadFailed,
                            ));
                        }
                    }
                    Err(failure) => return Err(failure),
                }
            }
            if let Some(warning) = lists
                .as_ref()
                .and_then(|lists| lists.context_pending.as_ref())
            {
                for entry in &mut symbols {
                    if let Some(FacetsEntry::Read(facets)) = entry {
                        facets.warnings.push(warning.clone());
                    }
                }
            }
            for (slot, id) in symbols.iter_mut().zip(&params.fqdn) {
                if slot.is_none() {
                    let mut single = params.clone();
                    single.fqdn = SymbolFqdns::one(id.clone());
                    let read = Box::pin(self.read_symbol_facets(single)).await;
                    *slot = Some(match read {
                        Ok(Json(facets)) => FacetsEntry::Read(facets),
                        Err(ToolFailure::Registered(failure, _))
                            if several
                                && failure.registered().slug()
                                    == errors::server::read_symbol_not_found::SLUG =>
                        {
                            FacetsEntry::unavailable(
                                id.clone(),
                                SymbolUnavailableReason::ReadFailed,
                            )
                        }
                        Err(failure) => return Err(failure),
                    });
                }
            }
            Ok(Json(FacetsResult {
                symbols: symbols.into_iter().flatten().collect(),
            }))
        }))
        .await
    }

    /// Reads the facets of the one symbol `params` names.
    async fn read_symbol_facets(
        &self,
        params: FacetsParams,
    ) -> Result<Json<SymbolFacets>, ToolFailure> {
        let [symbol] = params.fqdn.as_slice() else {
            return Err(errors::server::read_invalid()
                .field("fqdn")
                .violation("one read names one symbol")
                .error()
                .mcp()
                .tool_failure(wire::ErrorPhase::Read));
        };
        if is_release_symbol(symbol) {
            return self.global_facets(&params).await;
        }
        let git = params.revision.as_ref().and_then(Revision::git_revision);
        if git.is_some() {
            return self
                .read_at(git, move |reads| candidates::project_facets(reads, &params))
                .await;
        }
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_or_preparing(wire::ErrorPhase::Read, deadline)
            .await?;
        if resolved.published.preparation.is_some() {
            return Err(facets_preparing_failure(&resolved));
        }
        self.current_tree_read(&resolved, false, move |reads| {
            candidates::project_facets(reads, &params)
        })
        .await
    }

    /// Runs one read against the tree the request names - the current
    /// snapshot, or a snapshot built at the commit `git` resolves to - behind
    /// the acceptance gate every request passes.
    ///
    /// A revision snapshot is built per request from the workspace's git
    /// objects, under the same `[source]` policy and bounds as the current
    /// one; `[providers.history] enabled = false` refuses it.
    async fn read_at<Answer>(
        &self,
        git: Option<rift_protocol::read::RevisionId>,
        operation: impl FnOnce(&ReadService) -> Result<Answer, RiftError> + Send + 'static,
    ) -> Result<Json<Answer>, ToolFailure>
    where
        Answer: ReadAnswer + Send + 'static,
    {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(wire::ErrorPhase::Read, deadline)
            .await?;
        let Some(git) = git else {
            return self.current_tree_read(&resolved, true, operation).await;
        };
        let RevisionRead {
            root,
            limits,
            visibility,
            text_inclusion,
            languages,
            history,
        } = self.revision_read(&resolved.published)?;
        let stored = self.history.as_ref().map(|lane| lane.stored().clone());
        let cache = self.blocking.content_cache();
        self.blocking
            .run("revision workspace read", move || {
                let reads = ReadService::at_revision_with_owner_and_cache(
                    (&root, rift_protocol::identity::SymbolNamespace::Local),
                    &git,
                    limits,
                    &visibility,
                    (&text_inclusion, &languages),
                    history,
                    cache,
                )?;
                if let Some(stored) = &stored {
                    reads.attach_history_store(stored);
                }
                operation(&reads)
            })
            .await
            .map(Json)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))
    }

    /// The workspace policy one read of committed source applies, derived once from the
    /// accepted configuration: the served root, the index bounds, the `[source]` matcher,
    /// the `[search.text]` selection, the configured language entries, and the
    /// `[providers.history]` table a served snapshot carries forward.
    ///
    /// Committed source is what `[providers.history]` gates, so a workspace that turns the
    /// table off refuses here, before any revision is resolved.
    fn revision_read(&self, published: &PublishedWorkspace) -> Result<RevisionRead, ToolFailure> {
        let configuration = published
            .configuration
            .accepted_for_tool(wire::ErrorPhase::Read)?;
        if !configuration.providers.history.enabled {
            return errors::server::read_unsupported()
                .capability("revision reads (providers.history disabled)")
                .mcp()
                .tool_failure(wire::ErrorPhase::Read)
                .fail();
        }
        Ok(RevisionRead {
            root: self.root.clone(),
            limits: published
                .configuration
                .index_limits(self.limits)
                .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?,
            visibility: SourceVisibility::from(&configuration.source),
            text_inclusion: rift_core::TextFileInclusion::from(&configuration),
            languages: rift_core::LanguageFileSelections::from(&configuration),
            history: configuration.providers.history.clone(),
        })
    }

    /// Runs one read against `resolved`'s current-tree snapshot, behind the acceptance
    /// gate every request passes, and adds the `stale_index` warning when that snapshot
    /// is served in spite of a recorded rebuild failure. Shared by `read_at`'s
    /// current-tree path and `search`, which resolves the publication itself first so the
    /// lexical tier's revision check and the identifier read it merges into can never
    /// straddle two different snapshots.
    async fn current_tree_read<Answer>(
        &self,
        resolved: &ResolvedWorkspace,
        include_local_preparation: bool,
        operation: impl FnOnce(&ReadService) -> Result<Answer, RiftError> + Send + 'static,
    ) -> Result<Json<Answer>, ToolFailure>
    where
        Answer: ReadAnswer + Send + 'static,
    {
        resolved
            .published
            .configuration
            .accepted_for_tool(wire::ErrorPhase::Read)?;
        let reads = Arc::clone(&resolved.published.reads);
        if let Some(history) = &self.history {
            reads.attach_history_store(history.stored());
        }
        let mut answer = self
            .blocking
            .run("current workspace read", move || operation(&reads))
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        if let Some(stale) = resolved.stale.clone() {
            answer.warnings_mut().push(stale);
        }
        if let Some(pending) = resolved.context_pending.clone() {
            answer.warnings_mut().push(pending);
        }
        if include_local_preparation
            && let Some(warning) = resolved
                .published
                .preparation
                .as_ref()
                .and_then(super::validation::LocalIndexPreparation::warning)
        {
            answer.warnings_mut().push(warning);
        }
        Ok(Json(answer))
    }

    /// Resolves the publication one search attempt reads. A search of another scope than
    /// `local`, and an outgoing walk of any scope, answers from the dependency context: the
    /// first resolve and every retry take the same wait and keep its warning.
    async fn search_workspace(
        &self,
        params: &SearchParams,
        deadline: RequestDeadline,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let resolved = self
            .published_workspace(wire::ErrorPhase::Read, deadline)
            .await?;
        let outgoing = params
            .traversal
            .as_ref()
            .is_some_and(|traversal| traversal.direction == TraversalDirection::Out);
        if params.scope != SearchScope::Local || outgoing {
            Ok(self.with_known_dependency_context(resolved, deadline).await)
        } else {
            Ok(resolved)
        }
    }

    /// Waits for the dependency context `resolved` still awaits, for a read that answers
    /// from that context: package and runtime answers, global routing, graph targets.
    ///
    /// The wait lasts [`STALE_FRESHNESS_WAIT`], the wait of a read behind the tree, and at
    /// most the share of the request's remaining budget [`CONTEXT_WAIT_BUDGET_DIVISOR`]
    /// leaves, so a version probe that does not return never costs such a read its answer.
    /// A read whose wait ends with the context still pending answers from the pending
    /// publication with the `dependency_context_pending` warning. The reserve a stale answer keeps is not
    /// taken out: the context of a small workspace arrives within the wait, and a request
    /// with a budget under that reserve would otherwise never see it. The read then takes the
    /// publication that shares this one's index and epoch with the context known, or
    /// answers from the pending one. A read that needs no context does not call this.
    async fn with_known_dependency_context(
        &self,
        mut resolved: ResolvedWorkspace,
        deadline: RequestDeadline,
    ) -> ResolvedWorkspace {
        let window = STALE_FRESHNESS_WAIT.min(deadline.remaining() / CONTEXT_WAIT_BUDGET_DIVISOR);
        let end = tokio::time::Instant::now() + window;
        resolved.published = self
            .dependency_context_known_by(resolved.published, end)
            .await;
        if resolved.published.reads.dependency_context_state()
            == rift_server::DependencyContextState::Pending
        {
            resolved.context_pending = Some(ReadWarning::DependencyContextPending);
        }
        resolved
    }

    /// `published`, or by `end` the publication that shares its index and epoch with the
    /// dependency context known.
    async fn dependency_context_known_by(
        &self,
        published: Arc<PublishedWorkspace>,
        end: tokio::time::Instant,
    ) -> Arc<PublishedWorkspace> {
        use rift_server::DependencyContextState;

        loop {
            if published.reads.dependency_context_state() == DependencyContextState::Known {
                return published;
            }
            let changed = self.validation.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let current = Arc::clone(&read_published(&self.published).await.current);
            let same_files = current.epoch == published.epoch
                && std::ptr::eq(
                    current.reads.workspace_index(),
                    published.reads.workspace_index(),
                );
            if !same_files {
                // A rebuild published meanwhile; the request keeps what it validated.
                return published;
            }
            if current.reads.dependency_context_state() == DependencyContextState::Known {
                return current;
            }
            if tokio::time::timeout_at(end, changed).await.is_err() {
                return published;
            }
        }
    }

    /// Returns one atomically published index and configuration policy.
    ///
    /// The wait ends at `deadline`, which the request took once from
    /// `[server] readiness_timeout` on the last accepted `rift.toml` - the
    /// default table's value while the file is invalid, since the acceptance
    /// failure itself is what a request meets once the wait ends. Index
    /// validation and a specific engine's readiness spend that one budget, never a fresh
    /// one each.
    async fn published_workspace(
        &self,
        phase: wire::ErrorPhase,
        deadline: RequestDeadline,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        // The reconciliation future is large; boxing it keeps every caller's future small.
        let resolved = Box::pin(self.published_for_revisions(phase, deadline)).await?;
        if let Some(refusal) = &resolved.current_tree_refusal {
            return refusal.as_ref().mcp().tool_failure(phase).fail();
        }
        Ok(resolved)
    }

    /// [`Self::published_workspace`] for a read tool that answers the initial preparation
    /// itself: a refusal that is the preparation window resolves to the preparing
    /// publication (see [`Self::preparing_refusal`]), so the tool answers its own indexing
    /// state as the read before it did. Any other failure stays a failure.
    async fn published_or_preparing(
        &self,
        phase: wire::ErrorPhase,
        deadline: RequestDeadline,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        match self.published_workspace(phase, deadline).await {
            Ok(resolved) => Ok(resolved),
            Err(failure) => self.preparing_refusal(&failure).await.ok_or(failure),
        }
    }

    /// The preparing publication a refused publication read answers from, when the refusal
    /// is the preparation window itself.
    ///
    /// While the initial preparation is still the publication, a transient refusal
    /// (`temporarily_unavailable`, retried with the same request) from the reconciliation
    /// is the indexing state: the read answers it as the read before it did, never as a
    /// failure between two preparing answers. Any other failure, a stopped supervisor, or
    /// a failed watcher stays a failure. The returned publication always holds its
    /// preparation and is never verified current.
    async fn preparing_refusal(&self, failure: &ToolFailure) -> Option<ResolvedWorkspace> {
        use crate::failure::WireFailure as _;
        use std::sync::atomic::Ordering;

        let ToolFailure::Registered(failure, phase) = failure else {
            return None;
        };
        let wire = failure.wire_error(*phase);
        if wire.code != rift_protocol::error::ErrorCode::TemporarilyUnavailable
            || wire.retry != rift_protocol::error::RetryDirective::SameRequest
            || self.validation.watch_failed.load(Ordering::Acquire)
            || !self.validation.supervisor_running.load(Ordering::Acquire)
        {
            return None;
        }
        let state = crate::validation::read_published(&self.published).await;
        let (current, _failure) = state.snapshot();
        drop(state);
        current.preparation.is_some().then(|| ResolvedWorkspace {
            published: current,
            verified_current: false,
            stale: None,
            context_pending: None,
            current_tree_refusal: None,
            capture_elapsed: Duration::ZERO,
        })
    }

    /// The publication a read of committed revisions alone uses for its configuration and
    /// history. It answers even when a Git workspace cannot serve the publication as its
    /// current tree.
    async fn published_for_revisions(
        &self,
        phase: wire::ErrorPhase,
        deadline: RequestDeadline,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let freshness = FreshnessWait::within(deadline);
        let Ok(result) =
            tokio::time::timeout_at(deadline.at(), self.reconcile_workspace(phase, freshness))
                .await
        else {
            let detail = self.readiness_stall(deadline.waited()).await;
            rift_tracing::warn!(
                component = "index",
                operation = "index.readiness",
                detail = detail.as_str(),
                "a request spent its whole readiness budget"
            );
            rift_tracing::publish_in_flight("readiness_timeout");
            return errors::server::read_unavailable()
                .operation("current workspace read")
                .detail(detail)
                .mcp()
                .tool_failure(phase)
                .fail();
        };
        result
    }

    /// What the elapsed wait was waiting for, in the words an operator can act
    /// on.
    ///
    /// "readiness deadline elapsed" alone sends a reader to the timeout, which
    /// is almost never the fault: the epochs say whether the index is behind
    /// the filesystem and by how far, and `rift server logs` holds the rebuild
    /// records that go with them.
    async fn readiness_stall(&self, timeout: Duration) -> String {
        let observed = self.validation.observed_epoch();
        let published = {
            let state = read_published(&self.published).await;
            let (current, _failure) = state.snapshot();
            current.epoch
        };
        let waited_ms = timeout.as_millis();
        if published == observed {
            return format!(
                "the index settled at epoch {published}, but workspace validation did not finish \
                 within {waited_ms}ms; read rift server logs for capture and rebuild records"
            );
        }
        format!(
            "the index is {behind} filesystem events behind the tree after {waited_ms}ms \
             (published epoch {published}, observed epoch {observed}); read rift server logs for \
             what the index lane did",
            behind = observed.saturating_sub(published)
        )
    }

    /// The deadline every wait in one request shares: the one a list read set for all its
    /// entries, else one starting now.
    async fn request_deadline(&self) -> RequestDeadline {
        if let Ok(deadline) = LIST_DEADLINE.try_with(|deadline| *deadline) {
            return deadline;
        }
        RequestDeadline::starting(self.readiness_timeout().await)
    }

    /// Runs `read`, a read of each entry of one list, under one deadline every entry shares.
    async fn under_one_deadline<T>(&self, read: impl std::future::Future<Output = T>) -> T {
        let deadline = self.request_deadline().await;
        LIST_DEADLINE.scope(deadline, read).await
    }

    /// The `[server] readiness_timeout` this request's waits are bounded by,
    /// read from whatever configuration is currently published - stale or
    /// not, since a deadline this call needs before validation can even
    /// begin cannot itself wait on that validation.
    async fn readiness_timeout(&self) -> Duration {
        rift_tracing::debug!(
            component = "index",
            operation = "index.readiness",
            "reading request readiness budget"
        );
        let state = read_published(&self.published).await;
        let (current, _failure) = state.snapshot();
        rift_tracing::debug!(
            component = "index",
            operation = "index.readiness",
            timeout_ms = current
                .configuration
                .server_configuration()
                .readiness_timeout
                .milliseconds(),
            "request readiness budget resolved"
        );
        Duration::from_millis(
            current
                .configuration
                .server_configuration()
                .readiness_timeout
                .milliseconds(),
        )
    }

    /// Reconciles native observations with an exact request-time capture of the tree.
    ///
    /// The capture reads every visible file to decide whether the publication still answers
    /// for this request, so it already knows which files moved. A request that finds the
    /// tree ahead of the publication names those files, and the rebuild it waits for
    /// reparses them alone; a moved `rift.toml`, a capture that failed, and a file whose
    /// inclusion an ignore file moved ask for the whole workspace (see
    /// [`Self::rebuild_reaches_capture`]). A read that finds the tree ahead of a complete
    /// publication whose rebuild failed returns that failure for Git workspaces. In an
    /// unversioned workspace it serves the previous publication with a warning. The next
    /// filesystem event retries the rebuild in either case. A failed startup
    /// preparation cannot answer the whole workspace from its empty or partial publication,
    /// so the read returns the recorded failure.
    ///
    /// The first is the filesystem epoch, which counts observations rather than content.
    /// [`IndexValidation::observe_locked`] increments it for every classified event, and
    /// [`watch_path_impact`] classifies from the path and the event kind without reading a
    /// byte, so a write that lands the bytes a file already held moves the epoch while
    /// every digest stays equal. The capture is the content comparison: a read accepts the
    /// publication whenever the capture finds no file moved under its configuration,
    /// whatever the epoch counter reads.
    ///
    /// The second is the attempt budget. Each attempt that finds the tree ahead asks for a
    /// rebuild and waits for its publication, and a read that spends the budget answers from
    /// the publication the last attempt resolved, with a `stale_index` warning naming what
    /// that attempt's capture found ahead. Configuration movement waits for acceptance and
    /// publication before the next capture; the last capture refuses if its configuration
    /// moved.
    ///
    /// An index capture superseded after the read's last capture began, while it ran or
    /// at publication, wakes the read before that publication, and the read captures
    /// again. A capture that differs from
    /// the previous one proves the tree moved during the read, so the read answers stale
    /// with the superseded epoch, which keeps a workspace under back-to-back rebuilds
    /// readable.
    ///
    /// A capture that matches the previous one proves no movement. The observation that
    /// superseded the rebuild reported what the read had already captured, such as the
    /// watcher's late report of the `.gitignore` write the read found, so the read asks for
    /// nothing again and spends no attempt. It waits again, and only a later supersession or
    /// a publication wakes it, so the readiness deadline bounds how often that repeats.
    async fn reconcile_workspace(
        &self,
        phase: wire::ErrorPhase,
        mut freshness: FreshnessWait,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let mut spent: Option<SpentCapture> = None;
        let mut wait = ReadWait::Capture;
        let mut previous: Option<PreviousCapture> = None;
        let mut attempts = 0;
        while attempts < INDEX_CAPTURE_ATTEMPTS_MAX {
            let reconciled = self.await_reconciliation(phase, wait, spent.as_ref(), &mut freshness);
            let Some((current, rebuild_failure)) = reconciled.await? else {
                return finish_reconciliation(wait, spent, phase);
            };
            let superseded_seen = self.validation.superseded_epoch();
            let capture = self
                .reconciliation_capture(&current, phase, attempts, superseded_seen)
                .await?;
            let configuration_matches = current.configuration.fingerprint == capture.configuration;
            if capture.tree.is_current()
                && configuration_matches
                && !self.project_environment_moved(&current, phase).await?
            {
                current.configuration.accepted_for_tool(phase)?;
                if let Some(old) = spent.take() {
                    old.release();
                }
                return Ok(ResolvedWorkspace::current(current, capture.capture_elapsed));
            }
            let changes = capture.tree.changes().clone();
            let moved = CaptureMovement::from_changes(&changes, !configuration_matches);
            if let Some(failure) = rebuild_failure {
                let reason = StaleIndexReason::RebuildFailed(&failure);
                return ResolvedWorkspace::stale(
                    current,
                    &capture.tree,
                    moved,
                    &reason,
                    phase,
                    capture.capture_elapsed,
                );
            }
            let owed_publication = previous.as_ref().is_some_and(|previous| {
                previous.awaits_publication(&current, &capture.tree, capture.configuration)
            });
            if configuration_matches && owed_publication {
                rift_tracing::debug!(
                    component = "index",
                    operation = "index.reconcile",
                    attempts,
                    "request capture still awaits publication"
                );
                wait = ReadWait::Rebuild { superseded_seen };
                continue;
            }
            let moved_since_previous = previous
                .as_ref()
                .filter(|previous| !previous.matches(&capture.tree, capture.configuration));
            attempts += 1;
            let requested_epoch = self
                .request_rebuild(&current, &changes, configuration_matches, phase, attempts)
                .await?;
            if configuration_matches
                && let Some(previous) = moved_since_previous
                && let Some(epoch) = self
                    .validation
                    .superseded_after(current.epoch.max(previous.superseded_seen))
            {
                let reason = StaleIndexReason::RebuildSuperseded {
                    epoch,
                    changes: &changes,
                };
                return ResolvedWorkspace::stale(
                    current,
                    &capture.tree,
                    moved,
                    &reason,
                    phase,
                    capture.capture_elapsed,
                );
            }
            wait = if configuration_matches {
                ReadWait::Rebuild { superseded_seen }
            } else {
                ReadWait::Configuration
            };
            previous = Some(PreviousCapture {
                tree: capture.tree.clone(),
                configuration: capture.configuration,
                requested_epoch,
                superseded_seen,
            });
            if let Some(old) = spent.replace(SpentCapture {
                current,
                tree: capture.tree,
                changes,
                moved,
                capture_elapsed: capture.capture_elapsed,
            }) {
                old.release();
            }
        }
        finish_reconciliation(wait, spent, phase)
    }

    /// The publication one reconciliation attempt compares, or `None` once the read stops
    /// waiting for the pending rebuild while `spent` holds a complete publication behind
    /// the tree the read can answer from, marked stale. Without one, the wait runs to the
    /// request's deadline.
    ///
    /// The first read of a pending rebuild waits until `freshness` ends, and records that
    /// it fell back when that gave the rebuild its whole window. A read that finds the
    /// record does not wait: its wait is polled once,
    /// so it still takes a publication the server holds by then.
    async fn await_reconciliation(
        &self,
        phase: wire::ErrorPhase,
        wait: ReadWait,
        spent: Option<&SpentCapture>,
        freshness: &mut FreshnessWait,
    ) -> Result<Option<(Arc<PublishedWorkspace>, Option<RecordedRebuildFailure>)>, ToolFailure>
    {
        let behind = spent.filter(|spent| {
            matches!(wait, ReadWait::Rebuild { .. }) && spent.current.preparation.is_none()
        });
        let Some(behind) = behind else {
            return self.await_current_workspace(phase, wait).await.map(Some);
        };
        let published_epoch = behind.current.epoch;
        let fell_back = self
            .validation
            .fell_back_from(published_epoch, &behind.tree);
        let waits = (!fell_back).then(|| freshness.end());
        let stale_at = waits.map_or_else(tokio::time::Instant::now, |end| end.at);
        let Ok(waited) =
            tokio::time::timeout_at(stale_at, self.await_current_workspace(phase, wait)).await
        else {
            if waits.is_some_and(|end| end.window == FreshnessWindow::Whole) {
                self.validation
                    .record_stale_fallback(published_epoch, &behind.tree);
            }
            rift_tracing::debug!(
                component = "index",
                operation = "index.reconcile",
                "request answers from the publication behind the tree"
            );
            return Ok(None);
        };
        waited.map(Some)
    }

    /// Whether a project environment `current`'s dependency context listed lists
    /// differently now, observed on the worker pool.
    ///
    /// A `uv sync` that installs from an unchanged lockfile moves no visible path, so the
    /// capture cannot see it; this observation is what asks for the rebuild that reads the
    /// context again. A context that listed no environment answers `false` without
    /// entering the pool.
    async fn project_environment_moved(
        &self,
        current: &PublishedWorkspace,
        phase: wire::ErrorPhase,
    ) -> Result<bool, ToolFailure> {
        if current.preparation.is_some() || !current.reads.observes_project_environment() {
            return Ok(false);
        }
        let reads = Arc::clone(&current.reads);
        self.blocking
            .run("project environment", move || {
                Ok(rift_tracing::traced!(
                    component = "index",
                    operation = "capture.environment",
                    { reads.project_environment_moved() }
                ))
            })
            .await
            .map_err(|error| error.mcp().tool_failure(phase))
    }

    /// Captures the tree one reconciliation attempt compares with `current`.
    ///
    /// A capture that fails says nothing about which files moved, so it asks for the whole
    /// workspace before the read refuses with the capture's own failure.
    async fn capture_read(
        &self,
        current: &Arc<PublishedWorkspace>,
        phase: wire::ErrorPhase,
    ) -> Result<(TreeCapture, ConfigurationFingerprint), ToolFailure> {
        self.capture_tree(current).await.map_err(|error| {
            if error.slug() != errors::server::read_cancelled::SLUG {
                let _ = self.validation.observe_whole_workspace();
            }
            error.mcp().tool_failure(phase)
        })
    }

    /// Captures the tree one reconciliation attempt compares with `current`, recording the
    /// capture's elapsed time.
    async fn reconciliation_capture(
        &self,
        current: &Arc<PublishedWorkspace>,
        phase: wire::ErrorPhase,
        attempts: usize,
        superseded_seen: u64,
    ) -> Result<ReconciliationCapture, ToolFailure> {
        let capture_started = tokio::time::Instant::now();
        let (tree, configuration) = self.capture_read(current, phase).await?;
        let capture_elapsed = capture_started.elapsed();
        rift_tracing::debug!(
            component = "index",
            operation = "index.reconcile",
            attempts,
            published_epoch = current.epoch,
            observed_epoch = self.validation.observed_epoch(),
            superseded_epoch = superseded_seen,
            tree_matches = tree.is_current(),
            configuration_matches = current.configuration.fingerprint == configuration,
            "request capture compared with publication"
        );
        Ok(ReconciliationCapture {
            tree,
            configuration,
            capture_elapsed,
        })
    }

    /// Asks the index supervisor for the rebuild one capture found owed.
    ///
    /// The request names the paths in `changes` when a rebuild naming them reaches what the
    /// capture read, and asks for the whole workspace otherwise. It answers the observation
    /// epoch the request moved the counter to.
    async fn request_rebuild(
        &self,
        current: &Arc<PublishedWorkspace>,
        changes: &PathChanges,
        configuration_matches: bool,
        phase: wire::ErrorPhase,
        attempts: usize,
    ) -> Result<u64, ToolFailure> {
        let observed = if configuration_matches
            && self
                .rebuild_reaches_capture(current, changes, phase)
                .await?
        {
            self.validation
                .observe_read_paths(changes.iter().map(|(path, _)| path.clone()))
        } else {
            self.validation.observe_whole_workspace()
        };
        let requested_epoch = observed.map_err(|error| error.mcp().tool_failure(phase))?;
        rift_tracing::debug!(
            component = "index",
            operation = "index.reconcile",
            attempts,
            requested_epoch,
            "request capture requested a rebuild"
        );
        Ok(requested_epoch)
    }

    /// Whether a rebuild naming the paths in `changes` reaches what the capture that found
    /// them read, decided on the worker pool.
    ///
    /// The capture walks the tree under the `.gitignore` files on disk, while a rebuild
    /// that names paths reads each one under the ignore files `current` compiled when it
    /// was built. A file an ignore file started or stopped excluding therefore reads there
    /// exactly as `current` holds it, so a rebuild naming it changes nothing. Only a rebuild
    /// of the whole workspace compiles the ignore files again.
    ///
    /// The watcher asks for that rebuild when it reports the ignore file's write, but a
    /// read cannot wait on the report: a slow runner delivers it after every capture
    /// attempt has asked for the same no-op rebuild and the read has answered stale.
    ///
    /// An ignore file decides whether a file is recorded, never its bytes, so only the
    /// files the capture found added or removed are read. A capture that found only
    /// modified files reads nothing and enters no pool.
    async fn rebuild_reaches_capture(
        &self,
        current: &Arc<PublishedWorkspace>,
        changes: &PathChanges,
        phase: wire::ErrorPhase,
    ) -> Result<bool, ToolFailure> {
        let added_or_removed: BTreeSet<rift_core::ProjectPath> = changes
            .iter()
            .filter(|(_, change)| !matches!(change, PathChange::Modified))
            .map(|(path, _)| path.clone())
            .collect();
        if added_or_removed.is_empty() {
            return Ok(true);
        }
        let published = Arc::clone(current);
        let root = self.root.clone();
        self.blocking
            .run("observed path read", move || {
                Ok(published.rebuild_moves_every(&root, &added_or_removed))
            })
            .await
            .map_err(|error| error.mcp().tool_failure(phase))
    }

    /// Compares every selected file with `current` and captures the configuration file's
    /// state, under `current`'s accepted policy, on the worker pool. A file whose proven
    /// stat did not move since `current` read it, or since the last capture compared it,
    /// is not read; [`LastCapture`] names the one rewrite that reuse misses.
    async fn capture_tree(
        &self,
        current: &Arc<PublishedWorkspace>,
    ) -> Result<(TreeCapture, ConfigurationFingerprint), RiftError> {
        #[cfg(test)]
        if let Some((forced, delay)) = self.forced_capture.installed() {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            return forced(current);
        }
        if current.preparation.is_some() {
            return self.capture_prepared_tree(current).await;
        }
        let root = self.root.clone();
        let reads = Arc::clone(&current.reads);
        let limits = current.configuration.index_limits(self.limits)?;
        let visibility = current.configuration.source_visibility();
        let text_inclusion = current.configuration.text_inclusion();
        let languages = current.configuration.language_file_selections();
        let last_capture = Arc::clone(&self.last_capture);
        let cancellation = self.validation.cancellation.clone();
        let validation = Arc::clone(&self.validation);
        let configuration = current.configuration.fingerprint;
        let prepared_capture = current.take_prepared_read_capture();
        rift_tracing::debug_span!(
            "index.reconcile",
            component = "index",
            operation = "capture.tree",
            epoch = current.epoch
        )
        .instrument(self.blocking.run_with_cancellation(
            "workspace capture",
            cancellation,
            move |cancellation| {
                let observed_epoch = validation.discovery_epoch();
                let recorded = last_capture
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let seed = prepared_capture
                    .as_ref()
                    .filter(|_| recorded.selection.is_none());
                let request_capture = seed.map(|_| Arc::clone(&recorded.files));
                let last = Arc::clone(seed.map_or(&recorded.files, |(_, capture)| capture));
                let selection = seed.map_or(recorded.selection, |(epoch, _)| {
                    Some((*epoch, configuration))
                });
                let selection_current = selection == Some((observed_epoch, configuration))
                    && !validation.watch_failed.load(Ordering::Acquire);
                drop(recorded);
                let cancelled = || cancellation.is_cancelled();
                let published = reads.workspace_index();
                let recaptured = if selection_current {
                    last.recapture_selected_cancellable(&root, limits, published, &cancelled)?
                } else {
                    None
                };
                let reused_selection = recaptured.is_some();
                let (tree, next) = match recaptured {
                    Some(captured) => captured,
                    None => rift_index::capture_changes_with_languages_cancellable(
                        &root,
                        limits,
                        &visibility,
                        (&text_inclusion, &languages),
                        (published, &last),
                        &cancelled,
                    )?,
                };
                if !crate::validation::captured_build_paths_match(&root, &reads, &|| {
                    cancellation.is_cancelled()
                })? {
                    return errors::server::read_unavailable()
                        .operation("workspace capture")
                        .detail("captured build paths changed during validation")
                        .fail();
                }
                last_capture
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .install(
                        next,
                        (observed_epoch, configuration),
                        request_capture.as_ref(),
                        reused_selection,
                        cancellation,
                    )?;
                let configuration = rift_tracing::traced!(
                    component = "index",
                    operation = "fingerprint.configuration",
                    { configuration_fingerprint(&root) }
                );
                Ok((tree, configuration))
            },
        ))
        .await
    }

    /// Validates only the selected paths represented by this immutable partial publication.
    /// A later batch cannot expand the scope while this request holds the earlier answer.
    async fn capture_prepared_tree(
        &self,
        current: &Arc<PublishedWorkspace>,
    ) -> Result<(TreeCapture, ConfigurationFingerprint), RiftError> {
        let published = Arc::clone(current);
        let root = self.root.clone();
        let last_capture = Arc::clone(&self.last_capture);
        self.blocking
            .run_with_cancellation(
                "prepared workspace capture",
                self.validation.cancellation.clone(),
                move |cancellation| {
                    let last = Arc::clone(
                        &last_capture
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .files,
                    );
                    let (tree, next) =
                        capture_prepared_workspace(&root, &published, &last, &|| {
                            cancellation.is_cancelled()
                        })?;
                    *last_capture
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = RequestCapture {
                        files: Arc::new(next),
                        selection: None,
                    };
                    Ok((tree, configuration_fingerprint(&root)))
                },
            )
            .await
    }

    /// Waits until published and observed epochs agree, or resolves what a recorded
    /// rebuild failure means for this request: a read answers from the publication and
    /// carries the failure.
    ///
    /// A read's first capture compares content even when observations are ahead. Changed
    /// source then waits for publication, unless an index capture was superseded after
    /// the current publication and after the read's last capture began. The read then
    /// captures again rather than wait for a publication a moving tree keeps superseding,
    /// and that capture decides whether the tree moved. A supersession recorded before the
    /// read's last capture began wakes nothing: that capture already read what came after
    /// it. Configuration movement keeps waiting for the epochs to agree.
    ///
    /// Every other job of this loop stands for a read: a watcher the backend reported
    /// broken refuses, a supervisor that stopped refuses while the epochs disagree, and a
    /// recorded rebuild failure is resolved before the read goes on, so the answer still
    /// carries that failure's `stale_index`.
    async fn await_current_workspace(
        &self,
        phase: wire::ErrorPhase,
        wait: ReadWait,
    ) -> Result<(Arc<PublishedWorkspace>, Option<RecordedRebuildFailure>), ToolFailure> {
        loop {
            let changed = self.validation.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let observed_epoch = self.validation.observed_epoch();
            rift_tracing::debug!(
                component = "index",
                operation = "index.readiness",
                ?wait,
                observed_epoch,
                "request reading publication"
            );
            let state = read_published(&self.published).await;
            let (current, failure) = state.snapshot();
            drop(state);
            if self.validation.watch_failed.load(Ordering::Acquire) {
                return errors::server::read_unavailable()
                    .operation("current workspace read")
                    .detail("filesystem watcher failed")
                    .mcp()
                    .tool_failure(phase)
                    .fail();
            }
            if current.epoch == observed_epoch {
                return Ok((current, None));
            }
            // The supervisor is the only publisher. Once it is gone the epochs can never
            // meet again, so waiting for them spends the whole readiness budget to reach
            // the same refusal, once per request, forever.
            if !self.validation.supervisor_running.load(Ordering::Acquire) {
                let cause = self
                    .validation
                    .supervisor_panic
                    .get()
                    .map_or_else(String::new, |payload| format!(" after a panic ({payload})"));
                return errors::server::read_unavailable()
                    .operation("current workspace read")
                    .detail(format!(
                        "the index supervisor stopped{cause}, so the index stays {behind} \
                         filesystem events behind the tree (published epoch {published}, \
                         observed epoch {observed_epoch}); restart the workspace server, and \
                         read rift server logs for what it did before it stopped",
                        behind = observed_epoch.saturating_sub(current.epoch),
                        published = current.epoch,
                    ))
                    .mcp()
                    .tool_failure(phase)
                    .fail();
            }
            if let Some((failed_epoch, error)) = failure
                && failed_epoch >= current.epoch
            {
                if current.preparation.is_some() {
                    return (&error).mcp().tool_failure(phase).fail();
                }
                let recorded = RecordedRebuildFailure {
                    epoch: failed_epoch,
                    observed_epoch,
                    error,
                };
                return Ok((current, Some(recorded)));
            }
            let capture = match wait {
                ReadWait::Capture => true,
                ReadWait::Rebuild { superseded_seen } => self
                    .validation
                    .superseded_after(current.epoch.max(superseded_seen))
                    .is_some(),
                ReadWait::Configuration => false,
            };
            if capture {
                return Ok((current, None));
            }
            rift_tracing::debug!(
                component = "index",
                operation = "index.readiness",
                ?wait,
                published_epoch = current.epoch,
                observed_epoch,
                superseded_epoch = self.validation.superseded_epoch(),
                "request waiting for publication"
            );
            changed.as_mut().await;
            rift_tracing::debug!(
                component = "index",
                operation = "index.readiness",
                "publication wait notified"
            );
        }
    }
}

impl RiftMcp {
    /// Answers with cached counts and settings from one publication, updating any live
    /// language server state from the engine pool serving that configuration.
    async fn read_map(&self, uri: &str) -> Result<ReadResourceResult, ErrorData> {
        self.ensure_workspace_root().await?;
        let current = Arc::clone(&read_published(&self.published).await.current);
        // The map lists the dependency context's packages.
        let current = self
            .dependency_context_known_by(
                current,
                tokio::time::Instant::now() + STALE_FRESHNESS_WAIT,
            )
            .await;
        if current.map.get().is_none() {
            let published = Arc::clone(&current);
            self.blocking
                .run("workspace map", move || {
                    let _ = published.workspace_map();
                    Ok(())
                })
                .await
                .map_err(|error| error.mcp().tool_error(wire::ErrorPhase::Read))?;
        }
        let map = current.workspace_map();
        if !map.languages.iter().any(|language| language.lsp.is_some()) {
            return resource::map_answer(uri, map);
        }
        let pool = self.engine_pool_for(&current).await;
        let mut map = map.clone();
        for language in &mut map.languages {
            if let Some(lsp) = &mut language.lsp {
                lsp.state = pool
                    .engine_for(&language.language)
                    .and_then(|engine| pool.state_for_key(engine.process_key()))
                    .unwrap_or(LspState::Stopped);
            }
        }
        resource::map_answer(uri, &map)
    }

    /// Refuses cached workspace resources after their root disappears.
    async fn ensure_workspace_root(&self) -> Result<(), ErrorData> {
        match tokio::fs::metadata(&self.root).await {
            Ok(metadata) if metadata.is_dir() => Ok(()),
            Ok(_) => errors::server::read_not_found()
                .path(self.root.display())
                .mcp()
                .tool_error(wire::ErrorPhase::Read)
                .fail(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                errors::server::read_not_found()
                    .path(self.root.display())
                    .mcp()
                    .tool_error(wire::ErrorPhase::Read)
                    .fail()
            }
            Err(error) => errors::server::read_storage()
                .path(self.root.display())
                .operation("read workspace root")
                .io(&error)
                .mcp()
                .tool_error(wire::ErrorPhase::Read)
                .fail(),
        }
    }
}

impl RiftMcp {
    /// The instructions `initialize` and `server/discover` answer: the global index's for a
    /// workspace whose `[search] default_scope` is `global`, else the workspace's.
    async fn served_instructions(&self) -> &'static str {
        let (published, _) = read_published(&self.published).await.snapshot();
        if published.configuration.search_configuration().default_scope == SearchScope::Global {
            GLOBAL_INSTRUCTIONS
        } else {
            WORKSPACE_INSTRUCTIONS
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for RiftMcp {
    fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::ListSkillsResult, ErrorData>> {
        let skills;
        let elapsed = rift_tracing::measure_elapsed!("skills/list", {
            skills = vec![crate::skills::entry()];
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(SKILLS_LIST)
            .served(context.protocol_version().as_ref())
            .record(&MCP_SERVER_OPERATION_DURATION, elapsed, Ending::Answered);
        std::future::ready(Ok(rmcp::model::ListSkillsResult::with_all_items(skills)))
    }

    fn get_skill(
        &self,
        request: rmcp::model::GetSkillRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::GetSkillResult, ErrorData>> {
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("skills/get", {
            answered = crate::skills::get(&request.uri).map(rmcp::model::GetSkillResult::new);
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(SKILLS_GET)
            .served(context.protocol_version().as_ref())
            .record(
                &MCP_SERVER_OPERATION_DURATION,
                elapsed,
                Ending::of(&answered),
            );
        std::future::ready(answered)
    }

    /// Routes the call as the generated `call_tool` does, then completes a Rift operating
    /// failure, including a refused parameter, as an `isError` result.
    ///
    /// Any other error stays the JSON-RPC error the router returned.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let parameter_failure = ParameterFailure::default();
        let _ = context.extensions.insert(parameter_failure.clone());
        let measured =
            McpRequest::tool_call(&request.name).served(context.protocol_version().as_ref());
        // `workspace` routes every record inside the request to this workspace's log store
        // when one process serves several workspaces.
        let span = rift_tracing::info_span!(
            "mcp.request",
            component = "mcp",
            operation = "tools/call",
            request_id = %context.id,
            tool = %request.name,
            mcp.method.name = TOOLS_CALL,
            gen_ai.tool.name = %request.name,
            workspace = %self.root.display(),
            error.type = rift_tracing::empty!()
        );
        let operation = span.clone();
        let _ = context.extensions.insert(operation.clone());
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("tools/call", {
            answered = span
                .instrument(async {
                    rift_tracing::debug!("tool request started");
                    if request.name == "symbols" {
                        let (published, _) = read_published(&self.published).await.snapshot();
                        let limit = 2.min(self.limits.results_max());
                        let examples = match published.reads.canonical_examples(limit) {
                            Ok(examples) => examples,
                            Err(error) => {
                                operation.record("error.type", error.slug().as_str());
                                return error
                                    .mcp()
                                    .tool_failure(wire::ErrorPhase::Read)
                                    .into_call_tool_result();
                            }
                        };
                        let _ = context.extensions.insert(SymbolExamples(examples));
                    }
                    let result = if request.name == "search_candidates" {
                        Box::pin(self.search_candidates_call(request, &operation)).await
                    } else if request.name == "search_retrieval" {
                        Box::pin(self.search_retrieval_call(request)).await
                    } else {
                        let routed = ToolCallContext::new(self, request, context);
                        match self.tool_router.call(routed).await {
                            Err(error) => {
                                let failure = parameter_failure.take().map_or_else(
                                    || ToolFailure::from(error),
                                    |failure| {
                                        ToolFailure::Registered(failure, wire::ErrorPhase::Read)
                                    },
                                );
                                if let ToolFailure::Registered(failure, _) = &failure {
                                    operation
                                        .record("error.type", failure.registered().slug().as_str());
                                }
                                failure.into_call_tool_result()
                            }
                            Ok(response) => Ok(response),
                        }
                    };
                    rift_tracing::debug!(
                        is_error = Ending::of_tool_call(&result) != Ending::Answered,
                        "tool request completed"
                    );
                    result
                })
                .await;
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        measured.record(
            &MCP_SERVER_OPERATION_DURATION,
            elapsed,
            Ending::of_tool_call(&answered),
        );
        answered
    }

    /// Lists the served tools. A workspace whose `[search] default_scope` is `global` lists
    /// examples that read a package release in place of the project examples.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, ErrorData> {
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|version| version >= rmcp::model::ProtocolVersion::V_2026_07_28);
        let reads_global = {
            let (published, _) = read_published(&self.published).await.snapshot();
            published.configuration.search_configuration().default_scope == SearchScope::Global
        };
        let mut tools;
        let elapsed = rift_tracing::measure_elapsed!("tools/list", {
            tools = self.tool_router.list_all();
            if reads_global {
                crate::schema::serve_global_examples(&mut tools);
            }
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(TOOLS_LIST)
            .served(context.protocol_version().as_ref())
            .record(&MCP_SERVER_OPERATION_DURATION, elapsed, Ending::Answered);
        Ok(rmcp::model::ListToolsResult {
            result_type: Some(rmcp::model::ResultType::COMPLETE),
            tools,
            meta: None,
            next_cursor: None,
            ttl_ms: supports_cache_hints.then_some(0),
            cache_scope: supports_cache_hints.then_some(rmcp::model::CacheScope::Public),
        })
    }

    fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListResourcesResult, ErrorData>> {
        let resources;
        let elapsed = rift_tracing::measure_elapsed!("resources/list", {
            resources = resource::declared_resources();
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(RESOURCES_LIST)
            .served(context.protocol_version().as_ref())
            .record(&MCP_SERVER_OPERATION_DURATION, elapsed, Ending::Answered);
        std::future::ready(Ok(ListResourcesResult::with_all_items(resources)))
    }

    fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListResourceTemplatesResult, ErrorData>> {
        let templates;
        let elapsed = rift_tracing::measure_elapsed!("resources/templates/list", {
            templates = Vec::new();
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(RESOURCE_TEMPLATES_LIST)
            .served(context.protocol_version().as_ref())
            .record(&MCP_SERVER_OPERATION_DURATION, elapsed, Ending::Answered);
        std::future::ready(Ok(ListResourceTemplatesResult::with_all_items(templates)))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let span = rift_tracing::info_span!(
            "mcp.request",
            component = "mcp",
            operation = "resources/read",
            request_id = %context.id,
            resource = %request.uri,
            workspace = %self.root.display()
        );
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("resources/read", {
            answered = span
                .instrument(async {
                    if let Some(answer) = crate::skills::read(&request.uri) {
                        Ok(answer.into())
                    } else if request.uri == resource::MAP_URI {
                        self.read_map(&request.uri).await.map(Into::into)
                    } else {
                        Err(ErrorData::resource_not_found(
                            format!("no resource is published at {:?}", request.uri),
                            None,
                        ))
                    }
                })
                .await;
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(RESOURCES_READ)
            .served(context.protocol_version().as_ref())
            .record(
                &MCP_SERVER_OPERATION_DURATION,
                elapsed,
                Ending::of(&answered),
            );
        answered
    }

    /// Answers as rmcp's default does: keeps the client's parameters as the peer's and
    /// negotiates the protocol version; records the request's duration. A workspace whose
    /// `[search] default_scope` is `global` answers instructions that read the global index.
    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::InitializeResult, ErrorData> {
        let instructions = self.served_instructions().await;
        let mut answered;
        let elapsed = rift_tracing::measure_elapsed!("initialize", {
            context.peer.set_peer_info(request.clone());
            answered = self.negotiate_initialize(&request);
            if let Ok(info) = &mut answered {
                info.instructions = Some(instructions.to_owned());
            }
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(INITIALIZE)
            .served(context.protocol_version().as_ref())
            .record(
                &MCP_SERVER_OPERATION_DURATION,
                elapsed,
                Ending::of(&answered),
            );
        answered
    }

    /// Answers as rmcp's default does; records the request's duration.
    fn ping(
        &self,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<(), ErrorData>> {
        let elapsed = rift_tracing::measure_elapsed!("ping", {})
            .ok()
            .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(PING)
            .served(context.protocol_version().as_ref())
            .record(&MCP_SERVER_OPERATION_DURATION, elapsed, Ending::Answered);
        std::future::ready(Ok(()))
    }

    /// Answers as rmcp's default does, with the instructions `initialize` answers: a
    /// workspace whose `[search] default_scope` is `global` describes the global index.
    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::DiscoverResult, ErrorData> {
        let mut info = self.get_info();
        info.instructions = Some(self.served_instructions().await.to_owned());
        Ok(rmcp::model::DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            info,
        ))
    }

    /// Carries no instructions: `initialize` and `discover` add the ones the published
    /// configuration selects.
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_skills()
                .build(),
        )
        .with_server_info(Implementation::new("rift", env!("CARGO_PKG_VERSION")));
        info.meta = Some(crate::identity::identity_meta(&self.identity));
        info
    }
}

/// The `initialize` instructions of a server reading its workspace.
const WORKSPACE_INSTRUCTIONS: &str = "Read the current workspace: `symbols` and `search` find \
     declarations, `facets` reads every declaration of a symbol with its source and syntax \
     structure, `edges` reads the direct edges of one symbol, and `flows` reads the call paths \
     from one symbol to another. \
     The rift://map resource reports effective language settings \
     and project layout. `rift server logs` reads the server's recorded diagnostics, \
     including while a tool refuses.";

/// The `initialize` instructions of a server whose `[search] default_scope` is `global`: it
/// reads the global index of package and runtime releases, not a workspace.
const GLOBAL_INSTRUCTIONS: &str = "Read the global index of package and runtime releases: \
     search finds their declarations, naming releases with `:packages` in `SERVICE :search`; \
     symbols reads one symbol at a release `revision`; facets reads its declarations with source and syntax structure.";

/// The engine pool held across requests, replaced when accepted LSP configuration changes.
///
/// Rebuilds recreate the published `ConfigurationState` but never the
/// long-lived services, so the hold compares the published tables against
/// the pool it keeps: unchanged tables reuse the running sessions, and
/// changed tables swap in a fresh pool and shut the replaced one down.
///
/// The lock is a std one, held for a compare or a swap and never across an await, so a
/// publication can hand the held pool its changed files from the blocking pool.
#[derive(Debug)]
pub(crate) struct EngineHold {
    root: PathBuf,
    pool: std::sync::Mutex<Arc<EnginePool>>,
}

impl EngineHold {
    /// Builds the hold with a pool for startup LSP configuration.
    pub(crate) fn new(
        root: PathBuf,
        definitions: BTreeMap<LspProcessKey, LspConfiguration>,
        bindings: BTreeMap<String, LspProcessKey>,
    ) -> Self {
        let pool = Arc::new(EnginePool::new(&root, definitions, bindings));
        Self {
            root,
            pool: std::sync::Mutex::new(pool),
        }
    }

    /// The held pool.
    fn held(&self) -> std::sync::MutexGuard<'_, Arc<EnginePool>> {
        self.pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Hands the held pool the files one publication changed against the one it
    /// replaced, when the pool runs an engine.
    ///
    /// An incremental rebuild's own `change_set` already names those files, so it is
    /// handed on as it stands. A full rebuild names none, so both publications'
    /// digests are compared, O(files), and only while an engine is running: a pool
    /// with none has no session to tell.
    pub(crate) fn owe_publication(
        &self,
        previous: &PublishedWorkspace,
        publishing: &PublishedWorkspace,
        change_set: &ChangeSet,
    ) {
        if Arc::ptr_eq(&previous.reads, &publishing.reads) {
            return;
        }
        let pool = Arc::clone(&self.held());
        if !pool.runs_an_engine() {
            return;
        }
        match change_set {
            ChangeSet::Incremental(changes) => pool.owe_changed_paths(changes),
            ChangeSet::Full => pool.owe_changed_paths(&PathChanges::between(
                &previous.reads.workspace_digests(),
                &publishing.reads.workspace_digests(),
            )),
        }
    }

    /// The pool serving `engines`: the held pool while its tables are
    /// unchanged, or a replacement built for the new tables.
    ///
    /// A replaced pool's sessions are shut down after the hold's lock is
    /// released, so concurrent callers proceed against the replacement
    /// while the old engines end; a request still holding the replaced
    /// pool finishes its exchange first, because shutdown takes each slot's
    /// own lock.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the swap skips the replaced pool's
    /// graceful shutdown; its children are then killed through the
    /// session's kill-on-drop arming once the last holder drops the pool.
    pub(crate) async fn pool_for(
        &self,
        definitions: BTreeMap<LspProcessKey, LspConfiguration>,
        bindings: BTreeMap<String, LspProcessKey>,
    ) -> Arc<EnginePool> {
        // The std guard lives in a block rather than ending at a `drop`: the compiler
        // counts a dropped `MutexGuard` as live across the await below, which would make
        // this future, and every tool future awaiting it, not `Send`.
        let (rebuilt, replaced) = {
            let mut held = self.held();
            if held.built_from(&definitions, &bindings) {
                return Arc::clone(&held);
            }
            let rebuilt = Arc::new(held.reconfigure(&self.root, definitions, bindings));
            let replaced = std::mem::replace(&mut *held, Arc::clone(&rebuilt));
            (rebuilt, replaced)
        };
        replaced.shutdown_replaced_by(&rebuilt).await;
        rebuilt
    }

    /// Ends the held pool's running engines; the pool stays usable and a
    /// later request respawns what it needs.
    pub(crate) async fn shutdown(&self) {
        let held = Arc::clone(&*self.held());
        held.shutdown().await;
    }
}

impl RiftMcp {
    /// The engine pool serving the currently published LSP configuration.
    ///
    /// The hold outlives rebuilds: a publication whose engine tables are
    /// unchanged reuses the running sessions, and one whose tables differ
    /// replaces the pool and shuts the old engines down.
    pub async fn engine_pool(&self) -> Arc<EnginePool> {
        let published = Arc::clone(&read_published(&self.published).await.current);
        self.engine_pool_for(&published).await
    }

    /// The engine pool serving one captured publication's LSP configuration.
    async fn engine_pool_for(&self, published: &PublishedWorkspace) -> Arc<EnginePool> {
        let (definitions, bindings) = published.configuration.lsp_runtime_configuration();
        self.engines.pool_for(definitions, bindings).await
    }

    /// Returns the shared engine hold for transport shutdown paths.
    pub(crate) fn engine_hold(&self) -> Arc<EngineHold> {
        Arc::clone(&self.engines)
    }
}

/// The fixture global API the `global_routing` suite serves packages from.
#[cfg(test)]
#[path = "../tests/global_api.rs"]
#[allow(
    dead_code,
    reason = "the unit suite reads one package through the shared fixture"
)]
mod global_api;

#[cfg(test)]
mod tests {
    /// `initialize` describes the global index on a server whose `[search] default_scope`
    /// is `global`, and the workspace on one reading it by default.
    #[tokio::test]
    async fn initialize_instructions_follow_the_default_scope() -> TestResult {
        assert_instructions_follow_the_default_scope(rmcp::ClientLifecycleMode::Initialize).await
    }

    /// `server/discover` answers the instructions `initialize` does, for both scopes.
    #[tokio::test]
    async fn discover_instructions_follow_the_default_scope() -> TestResult {
        assert_instructions_follow_the_default_scope(rmcp::ClientLifecycleMode::Discover {
            preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
        })
        .await
    }

    /// The workspace instructions name every read tool, so a client learns `edges` and
    /// `flows` exist before it lists the tools.
    #[test]
    fn workspace_instructions_name_every_read_tool() {
        let tools = RiftMcp::tool_router().list_all();
        for name in ["symbols", "search", "facets", "edges", "flows"] {
            assert!(
                tools.iter().any(|tool| tool.name == name),
                "the served surface must carry {name}"
            );
            assert!(
                super::WORKSPACE_INSTRUCTIONS.contains(&format!("`{name}`")),
                "{name}: {}",
                super::WORKSPACE_INSTRUCTIONS
            );
        }
    }

    /// Opens a client with `lifecycle` against a workspace reading its index by default and
    /// one whose `[search] default_scope` is `global`, and asserts the instructions it reads
    /// and the `search` examples `tools/list` answers. The listing also opens the session a
    /// `server/discover` probe leaves unselected.
    async fn assert_instructions_follow_the_default_scope(
        lifecycle: rmcp::ClientLifecycleMode,
    ) -> TestResult {
        use rmcp::ClientServiceExt as _;
        for (configuration, expected, reads_global) in [
            ("", super::WORKSPACE_INSTRUCTIONS, false),
            (
                "[global]\nenabled = false\n\n[search]\ndefault_scope = \"global\"\n",
                super::GLOBAL_INSTRUCTIONS,
                true,
            ),
        ] {
            let directory = tempfile::tempdir()?;
            super::hermetic_workspace(directory.path(), configuration)?;
            fs::write(directory.path().join("lib.rs"), "fn alpha() {}\n")?;
            let root = directory.path().canonicalize()?;
            let server = RiftMcp::build_settled(&root, WorkspaceIndexLimits::default()).await?;
            let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
            let server_task = tokio::spawn(async move {
                let service = server
                    .serve(server_transport)
                    .await
                    .expect("server must initialize");
                service.waiting().await.expect("server must stop cleanly");
            });
            let client = ().serve_with_lifecycle(client_transport, lifecycle.clone()).await?;
            let instructions = client
                .peer_info()
                .and_then(|info| info.instructions.clone());
            assert_eq!(
                instructions.as_deref(),
                Some(expected),
                "{lifecycle:?} {configuration:?}"
            );
            let mut expected_tools = RiftMcp::tool_router().list_all();
            if reads_global {
                crate::schema::serve_global_examples(&mut expected_tools);
            }
            let search_examples = |tools: &[rmcp::model::Tool]| {
                tools
                    .iter()
                    .find(|tool| tool.name == "search")
                    .and_then(|tool| tool.input_schema.get("examples").cloned())
            };
            assert_eq!(
                search_examples(&client.list_all_tools().await?),
                search_examples(&expected_tools),
                "{lifecycle:?} {configuration:?}"
            );
            client.cancel().await?;
            server_task.await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn external_create_of_a_text_file_populates_lexical_search() -> TestResult {
        let (directory, server) = fixture().await?;
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server must initialize");
            service.waiting().await.expect("server must stop cleanly");
        });
        let client = ().serve(client_transport).await?;

        fs::write(
            directory.path().join("notes.txt"),
            "the migration guide covers replacing every legacy unit\n",
        )?;
        search_until_hit(client.peer(), "replacing legacy unit", "notes.txt").await?;

        client.cancel().await?;
        server_task.await?;
        Ok(())
    }

    /// One named LSP definition and its exact language binding, built through
    /// serde so the optional keys carry their documented defaults.
    fn lsp_runtime_configuration(
        program: &str,
    ) -> (
        std::collections::BTreeMap<LspProcessKey, LspConfiguration>,
        std::collections::BTreeMap<String, LspProcessKey>,
    ) {
        let key = LspProcessKey::named("ty");
        let configuration = serde_json::from_value(json!({ "command": program }))
            .expect("the LSP configuration fixture deserializes");
        (
            std::collections::BTreeMap::from([(key.clone(), configuration)]),
            std::collections::BTreeMap::from([("python".to_owned(), key)]),
        )
    }

    #[tokio::test]
    async fn engine_hold_reuses_and_replaces_pools_by_runtime_configuration() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (definitions, bindings) = lsp_runtime_configuration("uvx");
        let hold = super::EngineHold::new(directory.path().to_path_buf(), definitions, bindings);
        let (definitions, bindings) = lsp_runtime_configuration("uvx");
        let first = hold.pool_for(definitions, bindings).await;
        let (definitions, bindings) = lsp_runtime_configuration("uvx");
        let second = hold.pool_for(definitions, bindings).await;
        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged configuration reuses the held pool"
        );
        let (definitions, bindings) = lsp_runtime_configuration("pyright");
        let replaced = hold.pool_for(definitions, bindings).await;
        assert!(
            !Arc::ptr_eq(&first, &replaced),
            "changed definitions replace the pool"
        );
        let (definitions, bindings) = lsp_runtime_configuration("pyright");
        assert!(replaced.built_from(&definitions, &bindings));
        hold.shutdown().await;
        Ok(())
    }

    /// A fake engine that registers one `**/*.rs` file watcher once initialized and
    /// appends every `workspace/didChangeWatchedFiles` body it receives to the log named
    /// by `$1`. It answers every request with an empty list and ends on `exit`.
    ///
    /// It handles one message at a time, in the order they arrive, so the answer to a
    /// request follows everything the engine did for the messages sent before it.
    #[cfg(unix)]
    const WATCHING_ENGINE: &str = r#"log="$1"
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}" ;;
    *'"method":"initialized"'*)
      frame '{"jsonrpc":"2.0","id":"watch","method":"client/registerCapability","params":{"registrations":[{"id":"watch-rust","method":"workspace/didChangeWatchedFiles","registerOptions":{"watchers":[{"globPattern":"**/*.rs"}]}}]}}' ;;
    *'"method":"workspace/didChangeWatchedFiles"'*)
      printf '%s\n' "$body" >> "$log" ;;
    *'"method":"exit"'*)
      exit 0 ;;
    *'"id":'[0-9]*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}" ;;
  esac
done
"#;

    /// An incremental rebuild's own change set reaches the engine as it stands,
    /// and a full rebuild's changes come from comparing both publications' digests.
    /// The incremental set names `carried.rs`, which neither publication holds, so
    /// only the carried set can name it; the full rebuild names `lib.rs`, which the
    /// two publications hold with different bytes.
    ///
    /// Each exchange asks the engine for references and awaits the answer. The answer
    /// arrives after the watcher registration the batches need and after every batch
    /// sent before it, so the log is read only once both batches are written.
    #[cfg(unix)]
    #[tokio::test]
    async fn owe_publication_hands_on_an_incremental_change_set_and_compares_a_full_one()
    -> TestResult {
        let engine = tempfile::tempdir()?;
        let script = engine.path().join("engine.sh");
        let notified = engine.path().join("notified.log");
        fs::write(&script, WATCHING_ENGINE)?;
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(directory.path(), "")?;
        fs::write(directory.path().join("lib.rs"), "pub fn before() {}\n")?;
        let before = stable_candidate(directory.path(), 0)?;
        fs::write(directory.path().join("lib.rs"), "pub fn after() {}\n")?;
        let after = stable_candidate(directory.path(), 1)?;

        let key = LspProcessKey::named("rust");
        // The slot resends a request the engine answered empty through its retry
        // table, and this engine answers every request empty; one attempt sends it once.
        let table = json!({
            "command": ["sh", script.display().to_string(), notified.display().to_string()],
            "retry": { "attempts": 1 },
        });
        let configuration: LspConfiguration = serde_json::from_value(table)?;
        let hold = super::EngineHold::new(
            directory.path().to_path_buf(),
            std::collections::BTreeMap::from([(key.clone(), configuration)]),
            std::collections::BTreeMap::from([("rust".to_owned(), key.clone())]),
        );
        let pool = Arc::clone(&hold.held());
        let slot = pool.engine_by_key(&key).ok_or("the slot")?;
        let asked = rift_core::ProjectPath::new("lib.rs")?;
        let position = serde_json::from_value(json!({ "line": 0, "character": 0 }))?;
        let exchange = || {
            slot.request(|session| {
                let path = asked.clone();
                Box::pin(async move { session.references(&path, position).await })
            })
        };
        exchange().await?;
        assert!(
            pool.runs_an_engine(),
            "the first exchange started the engine"
        );

        let carried = rift_index::PathChanges::resolve(
            [(
                rift_core::ProjectPath::new("carried.rs")?,
                Some(rift_index::FileRecord::Identity(rift_core::FileDigest::of(
                    b"carried",
                ))),
            )],
            |_path| None,
        );
        hold.owe_publication(
            &before,
            &after,
            &rift_index::ChangeSet::Incremental(carried),
        );
        exchange().await?;
        hold.owe_publication(&before, &after, &rift_index::ChangeSet::Full);
        exchange().await?;

        let text = fs::read_to_string(&notified)?;
        let batches: Vec<&str> = text.lines().collect();
        assert_eq!(batches.len(), 2, "{text}");
        assert!(
            batches[0].contains("carried.rs") && !batches[0].contains("lib.rs"),
            "the incremental rebuild's own change set, not a comparison: {text}"
        );
        assert!(
            batches[1].contains("lib.rs") && !batches[1].contains("carried.rs"),
            "the full rebuild compares both publications' digests: {text}"
        );
        hold.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn engine_pool_serves_the_published_lsp_configuration() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(
            directory.path(),
            "[lsp.ty]\ncommand = \"uvx\"\n[languages.python]\ninclude = [\"**/*.py\"]\nlsp = \"ty\"\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let pool = server.engine_pool().await;
        let language = |name: &str| rift_protocol::read::Language {
            name: name.to_owned(),
            dialect: None,
        };
        assert!(
            pool.engine_for(&language("python")).is_some(),
            "the accepted binding serves its language"
        );
        assert!(
            pool.engine_for(&language("rust")).is_none(),
            "an unclaimed language answers no engine"
        );
        let again = server.engine_pool().await;
        assert!(
            Arc::ptr_eq(&pool, &again),
            "unchanged published configuration reuses the held pool"
        );
        Ok(())
    }

    /// The design's headline shape - one exact language, one inline command
    /// string, no repeated language list and no argument list - reaches an
    /// engine for that language and for no other.
    #[tokio::test]
    async fn an_inline_command_string_serves_its_exact_language() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(
            directory.path(),
            "[languages.rust]\nlsp.command = \"rust-analyzer\"\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let pool = server.engine_pool().await;
        let language = |name: &str, dialect: Option<&str>| rift_protocol::read::Language {
            name: name.to_owned(),
            dialect: dialect.map(str::to_owned),
        };
        assert!(
            pool.engine_for(&language("rust", None)).is_some(),
            "an inline command string serves its own language"
        );
        assert!(
            pool.engine_for(&language("typescript", Some("tsx")))
                .is_none(),
            "no other exact language selects that process"
        );
        Ok(())
    }

    /// A language entry turned off contributes neither its inline process
    /// definition nor a binding, so nothing can start it.
    #[tokio::test]
    async fn a_disabled_language_binds_no_engine() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(
            directory.path(),
            "[languages.rust]\nenabled = false\nlsp.command = \"rust-analyzer\"\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let pool = server.engine_pool().await;
        assert!(
            pool.engine_for(&rift_protocol::read::Language {
                name: "rust".to_owned(),
                dialect: None,
            })
            .is_none(),
            "a disabled entry selects no process"
        );
        Ok(())
    }

    #[tokio::test]
    async fn engine_pool_for_a_capture_does_not_adopt_a_later_publication() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(
            directory.path(),
            "[lsp.ty]\ncommand = \"uvx\"\n[languages.python]\ninclude = [\"**/*.py\"]\nlsp = \"ty\"\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        server.validation.cancellation.cancel();
        let earlier = Arc::clone(&server.published.read().await.current);

        super::hermetic_workspace(
            directory.path(),
            "[languages.rust.lsp]\ncommand = \"rust-analyzer\"\n",
        )?;
        let later = stable_candidate(directory.path(), 1)?;
        server.published.write().await.current = Arc::clone(&later);

        let earlier_pool = server.engine_pool_for(&earlier).await;
        let (earlier_definitions, earlier_bindings) =
            earlier.configuration.lsp_runtime_configuration();
        assert!(earlier_pool.built_from(&earlier_definitions, &earlier_bindings));

        let later_pool = server.engine_pool().await;
        let (later_definitions, later_bindings) = later.configuration.lsp_runtime_configuration();
        assert!(later_pool.built_from(&later_definitions, &later_bindings));
        assert!(
            !earlier_pool.built_from(&later_definitions, &later_bindings),
            "captured request keeps its own LSP selection after publication moves"
        );
        Ok(())
    }

    #[tokio::test]
    async fn map_reports_named_inline_and_disabled_languages() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(directory.path().join("script.rb"), "puts 'beacon'\n")?;
        super::hermetic_workspace(
            directory.path(),
            "[lsp.shared]\ncommand = \"language-server\"\n\
             [languages.ruby]\ninclude = [\"**/*.rb\"]\nexecution = true\nlsp = \"shared\"\n\
             [languages.rust.lsp]\ncommand = \"rust-analyzer\"\n\
             [languages.toml]\nenabled = false\nexecution = true\nlsp = \"shared\"\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;

        let answer = server.read_map("rift://map").await?;
        let text = resource_json_text(&answer, "rift://map")?;
        let body: serde_json::Value = serde_json::from_str(&text)?;
        let languages = body["languages"]
            .as_array()
            .expect("workspace languages are an array");
        let language = |name: &str| {
            languages
                .iter()
                .find(|entry| entry["language"] == serde_json::json!(name))
                .expect("configured language is reported")
        };

        let rust = language("rust");
        assert_eq!(rust["lsp"]["process"], serde_json::json!("rust"));
        assert_eq!(rust["lsp"]["state"], serde_json::json!("stopped"));
        assert_eq!(
            rust["execution"],
            serde_json::json!(false),
            "execution stays off until its own entry enables it"
        );

        let ruby = language("ruby");
        assert_eq!(
            ruby["execution"],
            serde_json::json!(true),
            "an enabled entry carries its own execution permission"
        );
        assert_eq!(ruby["syntax"], serde_json::json!(false));
        assert_eq!(ruby["lsp"]["process"], serde_json::json!("shared"));
        assert_eq!(ruby["lsp"]["state"], serde_json::json!("stopped"));

        let toml = language("toml");
        assert_eq!(toml["enabled"], serde_json::json!(false));
        assert_eq!(toml["execution"], serde_json::json!(false));
        assert!(
            toml.get("lsp").is_none(),
            "disabled language omits LSP state"
        );
        Ok(())
    }
    use std::error::Error;
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::failure::{McpErrorExt as _, WireFailure as _};
    use rift_error::errors;
    use rift_index::WorkspaceIndexLimits;

    use rift_protocol::configuration::{LspConfiguration, SearchConfiguration};
    use rift_protocol::lock::ProductIdentity;
    use rift_protocol::read::{ReadWarning, SearchParams, SearchResult};
    use rift_ranking::{RankingInputKind, RankingWeights};
    use rift_search::RevisionScoped;
    use rift_server::{LspProcessKey, StoreAnswer};

    use rmcp::ServiceError;
    use rmcp::ServiceExt as _;
    use rmcp::model::{CallToolRequestParams, CallToolResult, ErrorCode};
    use serde_json::json;
    use sha2::{Digest as _, Sha256};

    use crate::validation::RebuildRequest;

    use super::{BlockingExecutor, Parameters, RequestDeadline, RiftMcp};
    use crate::storage::WorkspaceStorage;
    use crate::validation::lexical_double::StoreDouble;
    use crate::validation::{
        LexicalCommitState, LexicalLane, PublishedWorkspace, RebuildOutcome, WorkspaceCandidate,
        build_workspace_candidate, rebuild_workspace, record_rebuild_failure, unwatched,
        workspace_capture,
    };
    use rift_core::ProjectPath as CoreProjectPath;

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    pub(super) async fn starting_fixture() -> TestResult<(tempfile::TempDir, super::AssembledServer)>
    {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = RiftMcp::assemble(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await?;
        Ok((directory, assembled))
    }

    async fn preparation_resource(
        client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
        uri: &str,
    ) -> TestResult<serde_json::Value> {
        let answer = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new(uri.to_owned()))
            .await?;
        Ok(serde_json::from_str(&resource_json_text(&answer, uri)?)?)
    }

    /// The text of the one `application/json` content of a resource read.
    ///
    /// A read answers the compact `text/plain` content first and the JSON body second; every
    /// content carries the requested `uri`.
    fn resource_json_text(
        answer: &rmcp::model::ReadResourceResult,
        uri: &str,
    ) -> TestResult<String> {
        let mut json = None;
        for content in &answer.contents {
            let rmcp::model::ResourceContents::TextResourceContents {
                uri: found,
                mime_type,
                text,
                ..
            } = content
            else {
                return Err(format!("{uri}: every content must be text: {content:?}").into());
            };
            assert_eq!(found, uri, "every content carries the requested uri");
            match mime_type.as_deref() {
                Some("application/json") => {
                    assert!(
                        json.replace(text.clone()).is_none(),
                        "{uri}: one JSON content"
                    );
                }
                Some("text/plain") => {}
                other => return Err(format!("{uri}: unexpected media type {other:?}").into()),
            }
        }
        json.ok_or_else(|| format!("{uri}: no application/json content").into())
    }

    /// The compact text of a resource read: its first content, non-empty `text/plain`.
    fn resource_compact_text(
        answer: &rmcp::model::ReadResourceResult,
        uri: &str,
    ) -> TestResult<String> {
        match answer.contents.first() {
            Some(rmcp::model::ResourceContents::TextResourceContents {
                uri: found,
                mime_type,
                text,
                ..
            }) if found == uri
                && mime_type.as_deref() == Some("text/plain")
                && !text.is_empty() =>
            {
                Ok(text.clone())
            }
            other => Err(format!(
                "{uri}: the first content must be non-empty text/plain: {other:?}"
            )
            .into()),
        }
    }

    async fn call_facets(
        client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    ) -> TestResult<CallToolResult> {
        let request = CallToolRequestParams::new("facets").with_arguments(arguments(
            &json!({"fqdn": "rift://symbol/local/~/rust/beacon"}),
        )?);
        Ok(client.call_tool(request).await?)
    }

    fn assert_preparing_facets_refusal(answer: &CallToolResult) -> TestResult {
        assert_eq!(answer.is_error, Some(true));
        assert!(answer.structured_content.is_none());
        let [content] = answer.content.as_slice() else {
            return Err("facets read refusal has one content block".into());
        };
        let text = &content.as_text().ok_or("facets read refusal is text")?.text;
        assert!(text.contains(crate::output::INDEXING_MESSAGE), "{text}");
        assert_eq!(
            answer
                .meta
                .as_ref()
                .and_then(|meta| meta.0.get("rift/error"))
                .and_then(|failure| failure["identity"].as_str()),
            Some("rift.server.read_unavailable")
        );
        assert!(!text.contains("local_index_preparing"), "{text}");
        Ok(())
    }

    fn assert_peer_preparing(answer: &CallToolResult) -> TestResult {
        let structured = answer
            .structured_content
            .as_ref()
            .ok_or("structured preparation answer")?;
        assert!(structured.get("warnings").is_none());
        let coverage = answer
            .meta
            .as_ref()
            .and_then(|meta| meta.0.get(super::candidates::RETRIEVAL_COVERAGE_KEY))
            .ok_or("typed preparation metadata")?;
        assert_eq!(coverage, "index_preparing");
        Ok(())
    }

    async fn assert_answers_before_discovery(
        client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
        request: &CallToolRequestParams,
    ) -> TestResult {
        let answer = client.call_tool(request.clone()).await?;
        assert_peer_preparing(&answer)?;
        let value = preparation_resource(client, "rift://map").await?;
        assert!(value.get("warnings").is_none());
        let before_discovery = call_facets(client).await?;
        assert_preparing_facets_refusal(&before_discovery)?;
        Ok(())
    }

    #[tokio::test]
    async fn index_status_tracks_initial_preparation() -> TestResult {
        let (_directory, assembled) = starting_fixture().await?;
        let status = assembled.server.index_status().await;
        assert!(status.indexing);
        assert_eq!(status.prepared, Some(0));
        assert_eq!(status.total, None);
        let initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let status = assembled.server.index_status().await;
        assert!(status.indexing);
        assert!(status.total.is_some_and(|total| total > 0));
        crate::validation::prepare_initial_workspace_from(&assembled.context, initial).await?;
        assert_eq!(assembled.server.index_status().await.prepared, None);
        {
            let lane = &assembled.server.lexical;
            let landed = lane.landed();
            let publication = current_publication(&assembled.server).await;
            if matches!(
                lane.commit_report(publication.reads.tree_revision()).state,
                LexicalCommitState::Committing
            ) {
                tokio::time::timeout(UNWAITED_READ_MAX, landed).await?;
            }
        }
        assert!(!assembled.server.index_status().await.indexing);
        Ok(())
    }

    #[tokio::test]
    async fn preparation_serves_empty_answers_before_discovery_then_complete_facts() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (_directory, assembled) = starting_fixture().await?;
        let server = assembled.server.clone();
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server initializes");
            service.waiting().await.expect("server stops")
        });
        let client = ().serve(client_transport).await?;
        let request = CallToolRequestParams::new("search_retrieval").with_arguments(arguments(
            &json!({"pattern": "beacon", "target": "symbol", "scope": "local"}),
        )?);
        assert_answers_before_discovery(&client, &request).await?;
        let initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let map = preparation_resource(&client, "rift://map").await?;
        assert!(map.get("warnings").is_none());
        let rust = map["languages"]
            .as_array()
            .and_then(|languages| {
                languages
                    .iter()
                    .find(|language| language["language"] == "rust")
            })
            .ok_or("the preparation map carries Rust totals")?;
        assert_eq!(rust["files"], 1);
        assert_eq!(rust["symbols"], 0);
        assert_eq!(map["modules"][0]["path"], "src");
        assert_eq!(map["modules"][0]["files"], 1);
        assert_eq!(map["modules"][0]["symbols"], 0);

        let facets = call_facets(&client).await?;
        assert_preparing_facets_refusal(&facets)?;

        let answer = client.call_tool(request.clone()).await?;
        assert_peer_preparing(&answer)?;

        crate::validation::prepare_initial_workspace_from(&assembled.context, initial).await?;
        let answer = client.call_tool(request).await?;
        let complete: SearchResult = serde_json::from_value(
            answer
                .structured_content
                .ok_or("structured symbol answer")?,
        )?;
        assert_eq!(complete.results.len(), 1);
        assert!(
            !complete
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::LocalIndexPreparing { .. }))
        );
        let value = preparation_resource(&client, "rift://map").await?;
        assert!(value.get("warnings").is_none());
        assert_preparation_warnings_logged(&mut drain, assembled.server.root.as_ref())?;
        client.cancel().await?;
        serving.await?;
        Ok(())
    }

    /// A request-time capture refused while the initial preparation is the publication is
    /// the indexing state: `search` answers it as the read before it did, never as a failure.
    #[tokio::test]
    async fn a_refused_capture_during_preparation_answers_indexing_in_progress() -> TestResult {
        let (_directory, assembled) = starting_fixture().await?;
        let _initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let publication = Arc::clone(&assembled.server.published.read().await.current);
        assert!(publication.preparation.is_some());
        drop(publication);
        assembled.server.force_capture(|_| {
            errors::server::read_unavailable()
                .operation("workspace capture")
                .detail("captured build paths changed during validation")
                .fail()
        });
        let server = assembled.server.clone();
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server initializes");
            service.waiting().await.expect("server stops")
        });
        let client = ().serve(client_transport).await?;
        let request = CallToolRequestParams::new("search").with_arguments(arguments(
            &json!({"query": "ASK { ?s a :Symbol; :name \"beacon\" }"}),
        )?);
        let answer = client.call_tool(request).await?;
        assert_ne!(answer.is_error, Some(true), "{answer:?}");
        let text = answer
            .content
            .iter()
            .filter_map(|content| content.as_text())
            .map(|content| content.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains(crate::output::INDEXING_MESSAGE), "{text}");
        client.cancel().await?;
        serving.await?;
        Ok(())
    }

    /// A failure that is not the transient preparation window still fails while the
    /// initial preparation is the publication.
    #[tokio::test]
    async fn a_real_failure_during_preparation_still_fails() -> TestResult {
        use rift_protocol::query::{QUERY_MAX_RESULTS, QueryParams};

        let (_directory, assembled) = starting_fixture().await?;
        let _initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let limited = assembled
            .server
            .graph_query(QueryParams {
                query: "ASK { ?s a :Symbol }".to_owned(),
                max_results: QUERY_MAX_RESULTS + 1,
                ..Default::default()
            })
            .await;
        assert!(limited.is_err(), "a limit refusal must still fail");
        assembled.server.force_capture(|_| {
            errors::server::read_task()
                .operation("workspace capture")
                .detail("forced internal failure")
                .fail()
        });
        let refused = assembled
            .server
            .graph_query(QueryParams {
                query: "ASK { ?s a :Symbol }".to_owned(),
                ..Default::default()
            })
            .await;
        let Err(crate::output::ToolFailure::Registered(failure, _)) = refused else {
            return Err("an internal capture failure must still fail".into());
        };
        assert_eq!(failure.slug(), errors::server::read_task::SLUG);
        Ok(())
    }

    /// The identity of a registered tool failure.
    fn failure_identity(answer: &CallToolResult) -> Option<&str> {
        answer
            .meta
            .as_ref()
            .and_then(|meta| meta.0.get("rift/error"))
            .and_then(|failure| failure["identity"].as_str())
    }

    /// A request-time capture refused while the initial preparation is the publication is
    /// each read tool's own indexing state, never the capture's failure: `symbols` answers
    /// the symbol as preparing, `facets` refuses with the indexing message, and `flows`
    /// refuses with the missing coverage of an unready walk.
    #[tokio::test]
    async fn a_refused_capture_during_preparation_answers_each_read_tool_indexing_state()
    -> TestResult {
        let (_directory, assembled) = starting_fixture().await?;
        let _initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let publication = Arc::clone(&assembled.server.published.read().await.current);
        assert!(publication.preparation.is_some());
        drop(publication);
        assembled.server.force_capture(|_| {
            errors::server::read_unavailable()
                .operation("workspace capture")
                .detail("captured build paths changed during validation")
                .fail()
        });
        let server = assembled.server.clone();
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server initializes");
            service.waiting().await.expect("server stops")
        });
        let client = ().serve(client_transport).await?;
        let beacon = "rift://symbol/local/~/rust/beacon";

        let symbols = client
            .call_tool(
                CallToolRequestParams::new("symbols")
                    .with_arguments(arguments(&json!({"fqdn": beacon}))?),
            )
            .await?;
        assert_ne!(symbols.is_error, Some(true), "{symbols:?}");
        let text = symbols
            .content
            .iter()
            .filter_map(|content| content.as_text())
            .map(|content| content.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains(crate::output::INDEXING_MESSAGE), "{text}");

        let facets = call_facets(&client).await?;
        assert_preparing_facets_refusal(&facets)?;

        let flows = client
            .call_tool(
                CallToolRequestParams::new("flows")
                    .with_arguments(arguments(&json!({"from": beacon, "to": beacon}))?),
            )
            .await?;
        assert_eq!(flows.is_error, Some(true), "{flows:?}");
        assert_eq!(
            failure_identity(&flows),
            Some("rift.server.search_coverage_unavailable"),
            "{flows:?}"
        );
        client.cancel().await?;
        serving.await?;
        Ok(())
    }

    /// A real request-time capture failure during preparation still fails `symbols`,
    /// `facets`, and `flows` with that failure.
    #[tokio::test]
    async fn a_real_failure_during_preparation_still_fails_each_read_tool() -> TestResult {
        let (_directory, assembled) = starting_fixture().await?;
        let _initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        assembled.server.force_capture(|_| {
            errors::server::read_task()
                .operation("workspace capture")
                .detail("forced internal failure")
                .fail()
        });
        let server = assembled.server.clone();
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server initializes");
            service.waiting().await.expect("server stops")
        });
        let client = ().serve(client_transport).await?;
        let beacon = "rift://symbol/local/~/rust/beacon";
        for (tool, parameters) in [
            ("symbols", json!({"fqdn": beacon})),
            ("facets", json!({"fqdn": beacon})),
            ("flows", json!({"from": beacon, "to": beacon})),
        ] {
            let answer = client
                .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments(&parameters)?))
                .await?;
            assert_eq!(answer.is_error, Some(true), "{tool}: {answer:?}");
            assert_eq!(
                failure_identity(&answer),
                Some("rift.server.read_task"),
                "{tool}: {answer:?}"
            );
        }
        client.cancel().await?;
        serving.await?;
        Ok(())
    }

    fn assert_preparation_warnings_logged(
        drain: &mut rift_tracing::LogDrain,
        root: &std::path::Path,
    ) -> TestResult {
        let mut sources = std::collections::BTreeSet::new();
        for record in drain.queued_records() {
            if record.message() != "read warning" {
                continue;
            }
            let fields: serde_json::Value = serde_json::from_str(record.fields())?;
            if fields["warning_code"] != "local_index_preparing" {
                continue;
            }
            let request = &fields["root_span"]["fields"];
            assert_eq!(request["workspace"], root.display().to_string());
            if let Some(source) = request["tool"]
                .as_str()
                .or_else(|| request["resource"].as_str())
            {
                sources.insert(source.to_owned());
            }
        }
        assert_eq!(
            sources,
            ["facets", "rift://map", "search_retrieval"]
                .map(str::to_owned)
                .into()
        );
        Ok(())
    }

    async fn publish_first_matching_source_for_preparation(
        context: &crate::validation::IndexSupervisorContext,
    ) -> TestResult {
        let current = Arc::clone(&context.published.read().await.current);
        let (mut partial, mut preparation) = crate::validation::empty_workspace_preparation(
            &context.root,
            context.limits,
            current.configuration.clone(),
            current.epoch,
            &context.blocking.content_cache(),
        )?;
        preparation.discover(&current.configuration.source_visibility(), &|| false)?;
        let index = preparation.advance_to(2, &|| false)?;
        let (source_paths, other_paths) = preparation.prepared_path_classes()?;
        assert_eq!(
            source_paths,
            [
                CoreProjectPath::new("rift.toml")?,
                CoreProjectPath::new("src/lib.rs")?,
            ]
        );
        assert!(other_paths.is_empty());
        assert_eq!(preparation.prepared(), 2);
        assert_eq!(preparation.total(), Some(3));
        let reads = rift_server::ReadService::from_prepared_index(
            index,
            current.source_policy.as_ref().map(Arc::clone),
            Arc::new(rift_dependency::DependencyContext::default()),
            current.configuration.history_configuration(),
            current.configuration.dependencies_configuration(),
        );
        let mut progress = current
            .preparation
            .clone()
            .ok_or("discovery retains preparation")?;
        progress.prepared = preparation.prepared();
        progress.source_paths = Arc::new(source_paths);
        progress.other_paths = Arc::new(other_paths);
        let mut map =
            reads.workspace_preparation_map(&progress.map_source_paths, &progress.map_text_paths);
        map.warnings
            .push(progress.warning().ok_or("one source remains unprepared")?);
        let publication = Arc::get_mut(&mut partial).ok_or("fixture owns partial publication")?;
        publication.revision = *reads.workspace_revision();
        publication.reads = Arc::new(reads);
        publication.source_policy = current.source_policy.as_ref().map(Arc::clone);
        publication.preparation = Some(progress);
        publication.map = Arc::new(std::sync::OnceLock::from(map));
        context.published.write().await.current = partial;
        Ok(())
    }

    #[tokio::test]
    async fn partial_name_hit_warns_until_another_matching_file_is_prepared() -> TestResult {
        let (directory, assembled) = starting_fixture().await?;
        fs::write(directory.path().join("src/more.rs"), "pub fn beacon() {}\n")?;
        crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        // Issue #491: TOML configuration is a selected source before either Rust file.
        publish_first_matching_source_for_preparation(&assembled.context).await?;
        let server = assembled.server.clone();
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server initializes");
            service.waiting().await.expect("server stops")
        });
        let client = ().serve(client_transport).await?;
        let request =
            CallToolRequestParams::new("search_retrieval").with_arguments(arguments(&json!({
                "pattern": "beacon", "target": "symbol", "scope": "local", "include": {"source": true}
            }))?);
        let answer = client.call_tool(request.clone()).await?;
        assert_peer_preparing(&answer)?;
        let partial: SearchResult = serde_json::from_value(
            answer
                .structured_content
                .ok_or("structured partial symbol answer")?,
        )?;
        assert_eq!(partial.results.len(), 1);
        assert_eq!(
            partial.results[0].path.as_ref().map(|path| path.0.as_str()),
            Some("src/lib.rs")
        );
        assert_eq!(
            partial.results[0].source.as_deref(),
            Some("pub fn beacon() {}")
        );
        assert!(partial.warnings.is_empty());
        assembled.context.validation.observe_whole_workspace()?;
        let pending = assembled.context.validation.take_pending();
        assert_eq!(
            rebuild_workspace(&assembled.context, pending, workspace_capture()).await?,
            RebuildOutcome::Published
        );
        let answer = client.call_tool(request).await?;
        let complete: SearchResult = serde_json::from_value(
            answer
                .structured_content
                .ok_or("structured complete symbol answer")?,
        )?;
        let mut paths: Vec<_> = complete
            .results
            .iter()
            .filter_map(|hit| hit.path.as_ref())
            .map(|path| path.0.as_str())
            .collect();
        paths.sort_unstable();
        assert_eq!(paths, ["src/lib.rs", "src/more.rs"]);
        assert!(
            complete
                .results
                .iter()
                .all(|hit| hit.source.as_deref() == Some("pub fn beacon() {}"))
        );
        assert_ne!(complete.results[0].path, complete.results[1].path);
        assert_eq!(
            complete
                .results
                .iter()
                .find(|hit| hit.path == partial.results[0].path)
                .ok_or("completed source retains its partial name hit")?
                .hit,
            partial.results[0].hit
        );
        assert!(
            !complete
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::LocalIndexPreparing { .. }))
        );
        client.cancel().await?;
        serving.await?;
        Ok(())
    }

    #[test]
    fn package_and_runtime_symbols_are_release_symbols_and_project_symbols_are_not() {
        for (id, released) in [
            ("rift://symbol/cargo/demo/~/rust/demo/beacon", true),
            ("rift://symbol/stdlib/cpython/~/python/builtins/len", true),
            ("rift://symbol/local@sdk/~/rust/app/beacon", false),
            ("rift://symbol/local/~/rust/app/beacon", false),
        ] {
            let symbol = rift_protocol::read::SymbolFqdn::parse(id).expect("canonical symbol FQDN");
            assert_eq!(super::is_release_symbol(&symbol), released, "{id}");
        }
        assert!(rift_protocol::read::SymbolFqdn::parse("rift://symbol/").is_err());
    }

    /// Waits for background discovery or preparation to publish its refusal.
    async fn wait_for_recorded_rebuild_failure(server: &RiftMcp) -> TestResult {
        if tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let changed = server.validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let state = server.published.read().await;
                let (_, failure) = state.snapshot();
                drop(state);
                if failure.is_some() {
                    break;
                }
                changed.await;
            }
        })
        .await
        .is_err()
        {
            let state = server.published.read().await;
            let (current, failure) = state.snapshot();
            return Err(format!(
                "no startup failure after 10s: published_epoch={}, observed_epoch={}, \
                 preparation={}, failure_epoch={:?}, supervisor_running={}",
                current.epoch,
                server.validation.observed_epoch(),
                current.preparation.is_some(),
                failure.as_ref().map(|(epoch, _)| epoch),
                server.validation.supervisor_running.load(Ordering::Acquire),
            )
            .into());
        }
        Ok(())
    }

    /// Waits until one publication answers the current filesystem epoch without preparation.
    pub(super) async fn wait_for_complete_publication(server: &RiftMcp) -> TestResult {
        if tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let changed = server.validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let state = server.published.read().await;
                let (current, failure) = state.snapshot();
                let complete = current.preparation.is_none()
                    && failure.is_none()
                    && current.epoch == server.validation.observed_epoch();
                drop(state);
                if complete {
                    break;
                }
                changed.await;
            }
        })
        .await
        .is_err()
        {
            let state = server.published.read().await;
            let (current, failure) = state.snapshot();
            return Err(format!(
                "no complete publication after 10s: published_epoch={}, observed_epoch={}, \
                 preparation={}, failure_epoch={:?}, supervisor_running={}",
                current.epoch,
                server.validation.observed_epoch(),
                current.preparation.is_some(),
                failure.as_ref().map(|(epoch, _)| epoch),
                server.validation.supervisor_running.load(Ordering::Acquire),
            )
            .into());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_files_max_refusal_answers_with_its_cause_and_recovers() -> TestResult {
        const INDEXED_SOURCE_FILES: usize = 1_000;
        const VISIBLE_FILES_REQUIRED: usize = INDEXED_SOURCE_FILES + 1;
        const SOURCE_FILES_MAX: usize = 1_000;
        let directory = tempfile::tempdir()?;
        for file in 0..INDEXED_SOURCE_FILES {
            let contents = if file == 0 {
                "pub fn first_beacon() {}\n"
            } else {
                ""
            };
            fs::write(
                directory.path().join(format!("unit_{file:04}.rs")),
                contents,
            )?;
        }
        super::hermetic_workspace(
            directory.path(),
            &format!("[source]\nfiles = {SOURCE_FILES_MAX}\n"),
        )?;
        let server = RiftMcp::build(directory.path(), WorkspaceIndexLimits::default()).await?;

        wait_for_recorded_rebuild_failure(&server).await?;

        let error = search_symbols(&server, "first_beacon")
            .await
            .expect_err("an incomplete preparation must return its recorded refusal");
        let wire = error
            .data
            .ok_or("the failure carries its structured cause")?;
        assert_eq!(wire["code"], "limit_exceeded", "{wire}");
        assert_eq!(wire["phase"], "read", "{wire}");
        assert_eq!(wire["limit"]["field"], "source.files", "{wire}");
        assert_eq!(wire["limit"]["limit"], SOURCE_FILES_MAX, "{wire}");
        assert_eq!(wire["limit"]["required"], VISIBLE_FILES_REQUIRED, "{wire}");
        assert!(
            wire["message"].as_str().is_some_and(|message| {
                message.contains("workspace contains more files than its accepted limit of 1000")
            }),
            "the refusal names its files bound: {wire}"
        );
        assert!(
            wire.get("causes").is_none(),
            "the registered limit failure has no nested error: {wire}"
        );

        fs::remove_file(directory.path().join("unit_0999.rs"))?;
        server.validation.observe_whole_workspace()?;
        wait_for_complete_publication(&server).await?;

        let answer = search_symbols(&server, "first_beacon").await?;
        assert_eq!(answer.results.len(), 1, "the corrected workspace serves");
        assert!(
            answer.warnings.is_empty(),
            "the completed read has no warning"
        );
        stop_index_work(&server).await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_startup_preparation_queues_full_rebuild_after_path_event() -> TestResult {
        const SOURCE_FILES: usize = 514;
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("src"))?;
        for file in 0..SOURCE_FILES {
            fs::write(
                directory.path().join(format!("src/file-{file:04}.rs")),
                format!("pub fn marker_{file:04}() {{}}\n"),
            )?;
        }
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = RiftMcp::assemble(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await?;
        let initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let changed_path = "src/file-0512.rs";
        let changed_file = directory.path().join(changed_path);
        fs::remove_file(&changed_file)?;
        let error = crate::validation::prepare_initial_workspace_from(&assembled.context, initial)
            .await
            .expect_err("a missing selected file must refuse its preparation batch");
        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        assert_eq!(
            crate::failure::wire_code_for_error(&error).as_deref(),
            Some("temporarily_unavailable")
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
        let partial = Arc::clone(&assembled.server.published.read().await.current);
        assert_eq!(
            partial.preparation.as_ref().map(|state| state.prepared),
            Some(512),
            "the first checkpoint remains published after the second batch fails"
        );

        fs::write(&changed_file, "pub fn marker_0512() {}\n")?;
        assembled
            .context
            .validation
            .observe_paths([CoreProjectPath::new(changed_path)?])?;
        let request = assembled.context.validation.take_pending();
        assert!(
            request.work.covers_whole_workspace(),
            "an ordinary path event must preserve startup's full-rebuild request"
        );
        assert_eq!(
            rebuild_workspace(&assembled.context, request, workspace_capture()).await?,
            RebuildOutcome::Published
        );
        let complete = Arc::clone(&assembled.server.published.read().await.current);
        assert!(complete.preparation.is_none());
        let rust = complete
            .workspace_map()
            .languages
            .iter()
            .find(|language| language.language.name == "rust")
            .ok_or("complete publication includes Rust files")?;
        assert_eq!(rust.files, SOURCE_FILES as u64);
        Ok(())
    }

    #[tokio::test]
    async fn empty_restart_removes_recorded_lexical_files() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn restart_marker() {}\n",
        )?;
        super::hermetic_workspace(directory.path(), "")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        wait_for_complete_publication(&server).await?;
        let _ = search_after_population(&server, "restart_marker").await?;
        let publication = current_publication(&server).await;
        let derivation = crate::validation::derivation_revision(
            &rift_analysis::analyzer_digest(),
            &publication.configuration,
        );
        let search_index = server.search_index_handle();
        let recorded = search_index
            .recorded_lexical_files(&derivation)
            .await?
            .ok_or("source publication records lexical files")?;
        assert!(
            !recorded.is_empty(),
            "first workspace stores its source path"
        );

        stop_index_work(&server).await?;
        drop(search_index);
        drop(server);
        fs::remove_dir_all(directory.path().join("src"))?;
        fs::remove_file(directory.path().join("rift.toml"))?;

        let restarted =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        wait_for_complete_publication(&restarted).await?;
        let empty = search_after_population(&restarted, "restart_marker").await?;
        assert!(empty.results.is_empty(), "removed source has no search hit");
        assert!(
            !empty
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::LocalIndexPreparing { .. })),
            "empty workspace is source-ready"
        );
        let publication = current_publication(&restarted).await;
        let derivation = crate::validation::derivation_revision(
            &rift_analysis::analyzer_digest(),
            &publication.configuration,
        );
        let search_index = restarted.search_index_handle();
        let recorded = search_index
            .recorded_lexical_files(&derivation)
            .await?
            .ok_or("empty publication records its lexical state")?;
        assert!(recorded.is_empty(), "empty publication removes old rows");
        Ok(())
    }

    async fn fixture() -> TestResult<(tempfile::TempDir, RiftMcp)> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        Ok((directory, server))
    }

    /// Captures one declared Cargo library and returns its established beacon identity.
    async fn canonical_fixture()
    -> TestResult<(tempfile::TempDir, RiftMcp, rift_protocol::read::SymbolFqdn)> {
        canonical_fixture_with_configuration("").await
    }

    pub(super) async fn canonical_fixture_with_configuration(
        configuration: &str,
    ) -> TestResult<(tempfile::TempDir, RiftMcp, rift_protocol::read::SymbolFqdn)> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        super::hermetic_workspace(directory.path(), configuration)?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let (published, _) = crate::validation::read_published(&server.published)
            .await
            .snapshot();
        let answer = published
            .reads
            .lookup_symbol(&serde_json::from_value(json!({
                "name": "beacon", "language": "rust"
            }))?)?;
        let id = answer.hits[0]
            .symbol
            .fqdn
            .as_ref()
            .ok_or("declared beacon identity required")?;
        let id = rift_protocol::read::SymbolFqdn::parse(id.as_str())?;
        drop(published);
        Ok((directory, server, id))
    }

    /// Reads physical declarations through the public pattern search without requiring identity.
    async fn search_symbols(server: &RiftMcp, name: &str) -> Result<SearchResult, rmcp::ErrorData> {
        let params = serde_json::from_value(json!({
            "pattern": name, "target": "symbol", "scope": "local", "include": {"source": true}
        }))
        .expect("test search parameters must deserialize");
        server
            .answered_search(Parameters(params))
            .await
            .map(|result| result.0)
            .map_err(rmcp::ErrorData::from)
    }

    /// How long [`fresh_search_symbols`] reads again before it fails.
    const FRESH_ANSWER_BOUND: Duration = Duration::from_secs(30);

    /// The current publication once its dependency context is known: the second
    /// publication of a startup, which shares the index of the first. Waits on the
    /// publication change notification, within [`FRESH_ANSWER_BOUND`].
    async fn known_context_publication(
        server: &RiftMcp,
    ) -> TestResult<Arc<crate::validation::PublishedWorkspace>> {
        let bound = tokio::time::Instant::now() + FRESH_ANSWER_BOUND;
        loop {
            let changed = server.validation.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let current = current_publication(server).await;
            if current.reads.dependency_context_state()
                == rift_server::DependencyContextState::Known
            {
                return Ok(current);
            }
            if tokio::time::timeout_at(bound, changed).await.is_err() {
                return Err("the dependency context stayed pending".into());
            }
        }
    }

    /// Reads `name` again until the answer carries no `stale_index` warning.
    ///
    /// After an external edit a read waits at most the freshness window for the rebuild
    /// and then answers from the publication before it, marked stale; a test that asserts
    /// the edited content reads again until the rebuild publishes. Each read itself waits
    /// for the rebuild, and a stale answer waits for the server's next change before it reads
    /// again, so the loop does not sleep. Past [`FRESH_ANSWER_BOUND`] it fails
    /// with the last answer.
    async fn fresh_search_symbols(server: &RiftMcp, name: &str) -> TestResult<SearchResult> {
        let bound = tokio::time::Instant::now() + FRESH_ANSWER_BOUND;
        loop {
            let changed = server.validation.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let answer = search_symbols(server, name).await?;
            let stale = answer
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::StaleIndex { .. }));
            if !stale {
                return Ok(answer);
            }
            if tokio::time::timeout_at(bound, changed).await.is_err() {
                return Err(format!(
                    "no fresh answer for {name} within {FRESH_ANSWER_BOUND:?}: {answer:?}"
                )
                .into());
            }
        }
    }

    impl RiftMcp {
        async fn answered_search(
            &self,
            params: Parameters<SearchParams>,
        ) -> Result<super::Json<SearchResult>, super::ToolFailure> {
            let super::Json(answer) = self.search(params).await?;
            match answer {
                rift_protocol::search_read::SearchReadResult::Results(answer) => {
                    Ok(super::Json(*answer))
                }
                rift_protocol::search_read::SearchReadResult::Unavailable(answer) => {
                    panic!("this search must return results: {answer:?}")
                }
            }
        }
    }

    async fn run_search(server: &RiftMcp, query: &str) -> Result<SearchResult, rmcp::ErrorData> {
        let params: SearchParams = serde_json::from_value(json!({"query": query}))
            .expect("test search parameters must deserialize");
        server
            .answered_search(Parameters(params))
            .await
            .map(|result| result.0)
            .map_err(rmcp::ErrorData::from)
    }

    fn arguments(
        value: &serde_json::Value,
    ) -> TestResult<serde_json::Map<String, serde_json::Value>> {
        value
            .as_object()
            .cloned()
            .ok_or_else(|| "tool arguments must be an object".into())
    }

    fn stable_candidate(root: &std::path::Path, epoch: u64) -> TestResult<Arc<PublishedWorkspace>> {
        match build_workspace_candidate(
            root,
            WorkspaceIndexLimits::default(),
            &RebuildRequest::initial(epoch),
        )? {
            WorkspaceCandidate::Stable { published, .. } => Ok(published),
            WorkspaceCandidate::ConfigurationChanged | WorkspaceCandidate::Superseded => {
                Err("fixture configuration must remain stable".into())
            }
        }
    }

    #[tokio::test]
    async fn supervisor_cancellation_keys_off_the_last_clone() -> TestResult {
        let (directory, server) = fixture().await?;
        let validation = Arc::clone(&server.validation);
        let cloned = server.clone();
        drop(server);
        assert!(
            !validation.cancellation.is_cancelled(),
            "the supervisor must keep running while a clone still serves"
        );
        drop(cloned);
        assert!(
            validation.cancellation.is_cancelled(),
            "dropping the last clone must cancel the supervisor"
        );
        drop(directory);
        Ok(())
    }

    /// A file past `[providers.syntax] max_file` extracts no declaration. Under the default
    /// `[search.text] large_files = "split"` its text stays in the index, and under `skip` it
    /// leaves the index; either way a bound left it out, so no answer names it (D37) and the
    /// omission the build logs names the file, the bound, and the measured size.
    #[tokio::test]
    async fn build_logs_a_file_past_max_file_under_each_strategy() -> TestResult {
        let directory = tempfile::tempdir()?;
        let wide = "pub fn wide() {}\n";
        let max_file_bytes = 1_usize;
        assert!(wide.len() > max_file_bytes);
        fs::write(directory.path().join("wide.rs"), wide)?;
        let configuration = format!("[providers.syntax]\nmax_file = \"{max_file_bytes}b\"\n");
        super::hermetic_workspace(directory.path(), &configuration)?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        wait_for_complete_publication(&server).await?;
        let result = search_symbols(&server, "wide").await?;
        assert!(result.results.is_empty());
        let omission = |warning: &ReadWarning| {
            matches!(
                warning,
                ReadWarning::LargeFileUnparsed { .. } | ReadWarning::SourceUnavailable { .. }
            )
        };
        assert!(
            !result.warnings.iter().any(omission),
            "{:?}",
            result.warnings
        );
        drop(server);

        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("wide.rs"), wide)?;
        let configuration =
            "[providers.syntax]\nmax_file = \"1b\"\n\n[search.text]\nlarge_files = \"skip\"\n";
        super::hermetic_workspace(directory.path(), configuration)?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        wait_for_complete_publication(&server).await?;
        let result = search_symbols(&server, "wide").await?;
        assert!(result.results.is_empty());
        assert!(
            !result.warnings.iter().any(omission),
            "{:?}",
            result.warnings
        );
        // The build's record carries `path` and `reason` from the omission the publication
        // keeps; the record itself is asserted where the build runs on the test's thread
        // (`a_build_names_the_files_a_bound_left_out_up_to_a_bound_and_counts_the_rest`), so
        // this test needs no process-wide log capture.
        let expected_limit =
            format!("source file exceeds its accepted byte limit of {max_file_bytes}");
        let expected_observed = format!("observed {}", max_file_bytes + 1);
        let (published, _) = crate::validation::read_published(&server.published)
            .await
            .snapshot();
        let retained = published
            .reads
            .file_warning(&rift_core::ProjectPath::new("wide.rs")?)
            .cloned();
        drop(published);
        assert!(
            retained.as_ref().is_some_and(|warning| {
                let reason = warning.reason();
                warning.is_left_out_by_bound()
                    && reason.contains(expected_limit.as_str())
                    && reason.contains("field source.file_bytes")
                    && reason.contains(expected_observed.as_str())
            }),
            "the omission names the file, the bound, and the measured size: {retained:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn build_serves_a_workspace_holding_a_file_that_is_not_utf8() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("invalid.rs"), [0xff])?;
        let valid_declaration = "pub fn valid_declaration() {}\n";
        fs::write(directory.path().join("valid.rs"), valid_declaration)?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let result = search_symbols(&server, "valid_declaration")
            .await
            .map_err(|error| format!("the valid file must still serve: {error:?}"))?;
        assert_eq!(result.results.len(), 1);
        assert!(
            result.warnings.iter().any(|warning| matches!(
                warning,
                ReadWarning::SourceUnavailable { unit: Some(unit), .. } if unit.0.contains("invalid.rs")
            )),
            "the answer must name the file the index omitted: {:?}",
            result.warnings
        );
        drop(directory);
        Ok(())
    }

    #[tokio::test]
    async fn fresh_search_symbols_waits_for_each_external_publication() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let created = directory.path().join("external.rs");
        let renamed = directory.path().join("renamed.rs");
        for (step, (name, expected_path)) in [
            ("external_created", Some("external.rs")),
            ("external_modified", Some("external.rs")),
            ("external_modified", Some("renamed.rs")),
            ("external_modified", None),
        ]
        .into_iter()
        .enumerate()
        {
            match step {
                0 => fs::write(&created, "pub fn external_created() {}\n")?,
                1 => fs::write(&created, "pub fn external_modified() {}\n")?,
                2 => fs::rename(&created, &renamed)?,
                3 => fs::remove_file(&renamed)?,
                _ => unreachable!(),
            }
            let epoch = server.validation.observe_whole_workspace()?;
            // A recorded failure makes every single read answer stale immediately,
            // until the test publishes the change itself.
            record_failure_at(server, epoch).await?;
            let stale = search_symbols(server, name).await?;
            stale_index_of(&stale.warnings)?;

            let mut waiting = Box::pin(fresh_search_symbols(server, name));
            assert!(
                tokio::time::timeout(UNWAITED_READ_MAX, waiting.as_mut())
                    .await
                    .is_err(),
                "step {step}: a stale answer must wait for the covering publication"
            );
            assert_eq!(
                rebuild_workspace(
                    &assembled.context,
                    server.validation.take_pending(),
                    workspace_capture(),
                )
                .await?,
                RebuildOutcome::Published
            );
            let fresh = tokio::time::timeout(UNWAITED_READ_MAX, waiting).await??;
            assert!(stale_index_of(&fresh.warnings).is_err(), "{fresh:?}");
            let paths: Vec<_> = fresh
                .results
                .iter()
                .map(|hit| hit.path.as_ref().map(|path| path.0.as_str()))
                .collect();
            assert_eq!(
                paths,
                expected_path.into_iter().map(Some).collect::<Vec<_>>()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn external_create_modify_rename_and_delete_stay_current() -> TestResult {
        let (directory, server) = fixture().await?;
        let created = directory.path().join("external.rs");
        fs::write(&created, "pub fn external_created() {}\n")?;
        let result = fresh_search_symbols(&server, "external_created")
            .await
            .map_err(|error| format!("external create must reconcile: {error:?}"))?;
        assert_eq!(result.results.len(), 1);

        fs::write(&created, "pub fn external_modified() {}\n")?;
        let result = fresh_search_symbols(&server, "external_modified")
            .await
            .map_err(|error| format!("external modify must reconcile: {error:?}"))?;
        assert_eq!(result.results.len(), 1);
        assert!(
            fresh_search_symbols(&server, "external_created")
                .await?
                .results
                .is_empty()
        );

        let renamed = directory.path().join("renamed.rs");
        fs::rename(&created, &renamed)?;
        let result = fresh_search_symbols(&server, "external_modified")
            .await
            .map_err(|error| format!("external rename must reconcile: {error:?}"))?;
        let path = result.results[0]
            .path
            .as_ref()
            .expect("a project declaration carries path");
        assert!(
            path.0.ends_with("renamed.rs"),
            "hit must resolve to the renamed path: {path:?}"
        );

        fs::remove_file(renamed)?;
        let result = fresh_search_symbols(&server, "external_modified")
            .await
            .map_err(|error| format!("external delete must reconcile: {error:?}"))?;
        assert!(result.results.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn external_burst_coalesces_without_losing_final_bytes() -> TestResult {
        let (directory, server) = fixture().await?;
        let path = directory.path().join("burst.rs");
        for sequence in 0..32 {
            fs::write(&path, format!("pub fn burst_{sequence}() {{}}\n"))?;
        }
        let result = fresh_search_symbols(&server, "burst_31")
            .await
            .map_err(|error| format!("burst final state must reconcile: {error:?}"))?;
        assert_eq!(result.results.len(), 1);
        assert!(
            fresh_search_symbols(&server, "burst_0")
                .await?
                .results
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn external_oversized_file_is_skipped_then_recovers_when_bounded() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("lib.rs");
        fs::write(&path, "pub fn beacon() {}\n")?;
        let max_file_bytes = 60_usize;
        let configuration = format!(
            "[providers.syntax]\nmax_file = \"{max_file_bytes}b\"\n\n[search.text]\nlarge_files = \"skip\"\n"
        );
        super::hermetic_workspace(directory.path(), &configuration)?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;

        let oversized = format!("pub fn oversized() {{}}\n{}", " ".repeat(80));
        assert!(oversized.len() > max_file_bytes);
        let expected_limit =
            format!("source file exceeds its accepted byte limit of {max_file_bytes}");
        let expected_observed = format!("observed {}", max_file_bytes + 1);
        fs::write(&path, oversized)?;
        let skipped = fresh_search_symbols(&server, "oversized").await?;
        assert!(skipped.results.is_empty());
        // D37: the answer carries nothing for a file a bound left out; the publication the
        // read settled on keeps the omission with its bound and measured size.
        assert!(
            !skipped
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::SourceUnavailable { .. })),
            "{:?}",
            skipped.warnings
        );
        let (published, _) = crate::validation::read_published(&server.published)
            .await
            .snapshot();
        let retained = published
            .reads
            .file_warning(&rift_core::ProjectPath::new("lib.rs")?)
            .cloned();
        drop(published);
        assert!(
            retained.as_ref().is_some_and(|warning| {
                let reason = warning.reason();
                warning.is_left_out_by_bound()
                    && reason.contains(expected_limit.as_str())
                    && reason.contains("field source.file_bytes")
                    && reason.contains(expected_observed.as_str())
            }),
            "{retained:?}"
        );

        fs::write(&path, "pub fn recovered() {}\n")?;
        assert_eq!(
            fresh_search_symbols(&server, "recovered")
                .await?
                .results
                .len(),
            1,
            "bounded external edit must restore indexed content"
        );
        Ok(())
    }

    #[tokio::test]
    async fn ignore_policy_and_hard_floor_exclude_external_source() -> TestResult {
        let (directory, server) = fixture().await?;
        fs::write(
            directory.path().join("policy.rs"),
            "pub fn policy_hidden() {}\n",
        )?;
        assert_eq!(
            fresh_search_symbols(&server, "policy_hidden")
                .await?
                .results
                .len(),
            1
        );

        fs::write(directory.path().join(".gitignore"), "policy.rs\n")?;
        assert!(
            fresh_search_symbols(&server, "policy_hidden")
                .await?
                .results
                .is_empty()
        );
        fs::remove_file(directory.path().join(".gitignore"))?;
        assert_eq!(
            fresh_search_symbols(&server, "policy_hidden")
                .await?
                .results
                .len(),
            1
        );

        fs::create_dir(directory.path().join("target"))?;
        fs::write(
            directory.path().join("target/ignored.rs"),
            "pub fn hard_floor_hidden() {}\n",
        )?;
        assert!(
            fresh_search_symbols(&server, "hard_floor_hidden")
                .await?
                .results
                .is_empty()
        );
        Ok(())
    }

    /// The watcher here watches no path, so every observation comes from a read's own
    /// capture: reads after a `.gitignore` write wait for a fresh answer from the ignore
    /// files on disk however late the watcher reports that write.
    #[tokio::test]
    async fn ignore_file_changes_reach_a_read_without_a_watcher_event() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("policy.rs"),
            "pub fn policy_hidden() {}\n",
        )?;
        super::hermetic_workspace(directory.path(), "")?;
        let root = super::absolute_root(directory.path())?;
        let limits = WorkspaceIndexLimits::default();
        let assembled = RiftMcp::assemble_settled(
            root,
            limits,
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await?;
        let server = assembled.supervised().await;
        assert_eq!(
            search_symbols(&server, "policy_hidden")
                .await?
                .results
                .len(),
            1
        );

        fs::write(directory.path().join(".gitignore"), "policy.rs\n")?;
        let hidden = fresh_search_symbols(&server, "policy_hidden").await?;
        assert!(
            hidden.results.is_empty(),
            "a read after the ignore file hid policy.rs must not answer from it: {hidden:?}"
        );
        assert!(
            !hidden
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::StaleIndex { .. })),
            "a read after the ignore file changed must answer from a current publication: \
             {hidden:?}"
        );

        fs::remove_file(directory.path().join(".gitignore"))?;
        let shown = fresh_search_symbols(&server, "policy_hidden").await?;
        assert_eq!(
            shown.results.len(),
            1,
            "a read after the ignore file was removed must answer from policy.rs again: \
             {shown:?}"
        );
        assert!(
            !shown
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::StaleIndex { .. })),
            "a read after the ignore file was removed must answer from a current \
             publication: {shown:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn index_supervisor_shutdown_is_joined_and_idempotent() -> TestResult {
        let (_directory, server) = fixture().await?;
        let supervisor = server.index_supervisor();
        drop(server);
        assert!(supervisor.validation.cancellation.is_cancelled());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        supervisor.shutdown(deadline).await?;
        supervisor
            .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(30))
            .await?;
        assert!(supervisor.validation.task.lock().await.is_none());
        Ok(())
    }

    /// Occupied permits do not change the configured worker count (issue #503).
    #[tokio::test]
    async fn server_table_sizes_blocking_pool_and_queue_wait() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let configured = "[server]\nnum_workers = 2\nworker_queue_timeout = \"1250ms\"\n";
        super::hermetic_workspace(directory.path(), configured)?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        assert_eq!(server.blocking.queue_timeout_ms, 1_250);
        let held = tokio::time::timeout(
            Duration::from_millis(server.blocking.queue_timeout_ms),
            server.blocking.operations.acquire(),
        )
        .await??;
        assert!(server.blocking.operations.available_permits() < 2);
        assert_eq!(server.blocking.rayon_pool.current_num_threads(), 2);
        drop(held);
        Ok(())
    }

    #[tokio::test]
    async fn missing_server_table_keeps_default_blocking_policy() -> TestResult {
        let (_directory, server) = fixture().await?;
        let default_table = rift_protocol::configuration::ServerConfiguration::default();
        assert_eq!(
            server.blocking.queue_timeout_ms,
            default_table.worker_queue_timeout.milliseconds()
        );
        assert_eq!(
            server.blocking.rayon_pool.current_num_threads() as u64,
            default_table.num_workers
        );
        Ok(())
    }

    #[tokio::test]
    async fn invalid_configuration_builds_default_blocking_policy() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("rift.toml"),
            "[server]\nnum_workers = 0\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let default_table = rift_protocol::configuration::ServerConfiguration::default();
        assert_eq!(
            server.blocking.rayon_pool.current_num_threads() as u64,
            default_table.num_workers
        );
        Ok(())
    }

    #[tokio::test]
    async fn blocking_executor_queues_until_capacity_returns() {
        let executor = BlockingExecutor::isolated(1, 1_000);
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::sync_channel(0);
        let held_executor = executor.clone();
        let held = tokio::spawn(async move {
            held_executor
                .run("held operation", move || {
                    let _ = started_sender.send(());
                    release_receiver
                        .recv()
                        .expect("test must release held blocking operation");
                    Ok(1_u8)
                })
                .await
        });
        started_receiver
            .await
            .expect("held blocking operation must start");

        let queued_started = Arc::new(AtomicBool::new(false));
        let queued_flag = Arc::clone(&queued_started);
        let queued_executor = executor.clone();
        let (queued_ready_sender, queued_ready_receiver) = tokio::sync::oneshot::channel();
        let queued = tokio::spawn(async move {
            queued_ready_sender
                .send(())
                .expect("queue witness must still be listening");
            queued_executor
                .run("queued operation", move || {
                    queued_flag.store(true, Ordering::SeqCst);
                    Ok(2_u8)
                })
                .await
        });
        queued_ready_receiver
            .await
            .expect("queued task must reach acceptance");
        assert!(
            !queued_started.load(Ordering::SeqCst),
            "queued work must not start before capacity returns"
        );

        release_sender
            .send(())
            .expect("held blocking operation must accept release");
        assert_eq!(
            held.await
                .expect("held task must join")
                .expect("held operation must succeed"),
            1
        );
        assert_eq!(
            queued
                .await
                .expect("queued task must join")
                .expect("queued operation must succeed"),
            2
        );
        assert!(
            queued_started.load(Ordering::SeqCst),
            "queued work must start after capacity returns"
        );
    }

    #[tokio::test]
    async fn a_serial_writer_keeps_its_permit_and_releases_both_projection_workers() -> TestResult {
        let executor = BlockingExecutor::isolated(2, 2_000);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let writer_executor = executor.clone();
        let writer = tokio::spawn(async move {
            writer_executor
                .run_on_blocking_thread(
                    "transaction",
                    tokio_util::sync::CancellationToken::new(),
                    move |_, pool| {
                        assert_eq!(pool.install(rayon::current_num_threads), 2);
                        assert!(pool.current_thread_index().is_none());
                        let mut db = rusqlite::Connection::open_in_memory().expect("test database");
                        let transaction = db.transaction().expect("test transaction");
                        transaction
                            .execute_batch("CREATE TABLE writer(i)")
                            .expect("write");
                        let _ = started.send(());
                        let _ = wait.recv_timeout(Duration::from_secs(8));
                        transaction.commit().expect("commit");
                        Ok(())
                    },
                )
                .await
        });
        ready.await?;
        assert_eq!(executor.operations.available_permits(), 1);
        let read = tokio::time::timeout(
            Duration::from_secs(4),
            executor.run("foreground", || {
                Ok(rayon::broadcast(|worker| worker.index()))
            }),
        )
        .await;
        let _ = release.send(());
        writer.await??;
        let mut workers = read??;
        workers.sort_unstable();
        assert_eq!(workers, [0, 1]);
        assert_eq!(executor.operations.available_permits(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn blocking_executor_rejects_pre_cancelled_work() {
        let executor = BlockingExecutor::isolated(1, 1_000);
        let cancellation = tokio_util::sync::CancellationToken::new();
        cancellation.cancel();
        let started = Arc::new(AtomicBool::new(false));
        let work_started = Arc::clone(&started);
        let error = executor
            .run_with_cancellation("cancelled operation", cancellation, move |_| {
                work_started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect_err("pre-cancelled work must not dispatch");
        assert_eq!(error.slug(), errors::server::read_cancelled::SLUG);
        assert!(!started.load(Ordering::SeqCst));
        executor
            .run("operation after cancellation", || Ok(()))
            .await
            .expect("pre-cancelled admission must retain no permit");
    }

    #[tokio::test]
    async fn blocking_executor_cancels_work_waiting_for_capacity() {
        let executor = BlockingExecutor::isolated(1, 1_000);
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::sync_channel(0);
        let held_executor = executor.clone();
        let held = tokio::spawn(async move {
            held_executor
                .run("held operation", move || {
                    let _ = started_sender.send(());
                    release_receiver
                        .recv()
                        .expect("test must release held blocking operation");
                    Ok(())
                })
                .await
        });
        started_receiver
            .await
            .expect("held blocking operation must start");

        let cancellation = tokio_util::sync::CancellationToken::new();
        let queued_cancellation = cancellation.clone();
        let started = Arc::new(AtomicBool::new(false));
        let queued_started = Arc::clone(&started);
        let queued_executor = executor.clone();
        let (queued_ready_sender, queued_ready_receiver) = tokio::sync::oneshot::channel();
        let queued = tokio::spawn(async move {
            queued_ready_sender
                .send(())
                .expect("queue witness must still be listening");
            queued_executor
                .run_with_cancellation(
                    "cancelled queued operation",
                    queued_cancellation,
                    move |_| {
                        queued_started.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .await
        });
        queued_ready_receiver
            .await
            .expect("queued task must reach acceptance");
        tokio::task::yield_now().await;
        cancellation.cancel();
        let error = queued
            .await
            .expect("cancelled queued task must join")
            .expect_err("cancelled queue wait must fail");
        assert_eq!(error.slug(), errors::server::read_cancelled::SLUG);
        assert!(!started.load(Ordering::SeqCst));

        release_sender
            .send(())
            .expect("held blocking operation must accept release");
        held.await
            .expect("held task must join")
            .expect("held operation must succeed");
        executor
            .run("operation after queued cancellation", || Ok(()))
            .await
            .expect("cancelled queue wait must retain no permit");
    }

    #[tokio::test(start_paused = true)]
    async fn blocking_executor_queue_timeout_is_retryable_and_bounded() {
        const QUEUE_TIMEOUT_MS: u64 = 25;
        let executor = BlockingExecutor::isolated(1, QUEUE_TIMEOUT_MS);
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::sync_channel(0);
        let held_executor = executor.clone();
        let held = tokio::spawn(async move {
            held_executor
                .run("held operation", move || {
                    let _ = started_sender.send(());
                    release_receiver
                        .recv()
                        .expect("test must release held blocking operation");
                    Ok(())
                })
                .await
        });
        started_receiver
            .await
            .expect("held blocking operation must start");
        let queued_executor = executor.clone();
        let (queued_ready_sender, queued_ready_receiver) = tokio::sync::oneshot::channel();
        let queued = tokio::spawn(async move {
            queued_ready_sender
                .send(())
                .expect("timeout witness must still be listening");
            queued_executor.run("queued operation", || Ok(())).await
        });
        queued_ready_receiver
            .await
            .expect("timed operation must reach acceptance");
        tokio::time::advance(Duration::from_millis(QUEUE_TIMEOUT_MS + 1)).await;
        let error = queued
            .await
            .expect("queued task must join")
            .expect_err("queue wait beyond timeout must fail");
        assert_eq!(error.slug(), errors::server::read_capacity_timeout::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "operation" && value == "queued operation")
        );
        assert!(
            error.context().any(|(key, value)| {
                key == "timeout_ms" && value == QUEUE_TIMEOUT_MS.to_string()
            })
        );

        release_sender
            .send(())
            .expect("held blocking operation must accept release");
        held.await
            .expect("held task must join")
            .expect("held operation must succeed");
        executor
            .run("operation after timeout", || Ok(()))
            .await
            .expect("timed-out waiter must leave capacity reusable");
    }

    /// A blocking operation that waits past the queue timeout for the only worker permit
    /// names itself and the operation holding the permit, and the timeout publishes the
    /// table of operations in flight with that holder in it.
    #[tokio::test(start_paused = true)]
    async fn a_queue_timeout_names_the_operation_holding_the_worker_permit() -> TestResult {
        const QUEUE_TIMEOUT_MS: u64 = 25;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let executor = BlockingExecutor::isolated(1, QUEUE_TIMEOUT_MS);
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::sync_channel::<()>(0);
        let held_executor = executor.clone();
        let held = tokio::spawn(rift_tracing::traced!(
            component = "index",
            operation = "index.build",
            async move {
                held_executor
                    .run("held operation", move || {
                        let _ = started_sender.send(());
                        release_receiver
                            .recv()
                            .map_err(|_| errors::server::read_cancelled().error())
                    })
                    .await
            }
        ));
        started_receiver.await?;
        let queued_executor = executor.clone();
        let (queued_ready_sender, queued_ready_receiver) = tokio::sync::oneshot::channel();
        let queued = tokio::spawn(rift_tracing::traced!(
            component = "search",
            operation = "search.read",
            async move {
                let _ = queued_ready_sender.send(());
                queued_executor.run("queued operation", || Ok(())).await
            }
        ));
        queued_ready_receiver.await?;
        tokio::time::advance(Duration::from_millis(QUEUE_TIMEOUT_MS + 1)).await;
        let refusal = queued
            .await?
            .expect_err("the queue wait passed its timeout");
        assert_eq!(refusal.slug(), errors::server::read_capacity_timeout::SLUG);
        release_sender.send(())?;
        held.await??;
        drop(recorder);

        let records = drain.queued_records();
        let wait = records
            .iter()
            .find(|record| record.message() == "lock.wait")
            .ok_or("the wait closed with a record")?;
        let wait: serde_json::Value = serde_json::from_str(wait.fields())?;
        assert_eq!(wait["lock.name"], super::WORKER_PERMIT_LOCK, "{wait}");
        assert_eq!(wait["waiter"], "search.read", "{wait}");
        assert_eq!(wait["holder"], "index.build", "{wait}");
        assert_eq!(wait["outcome"], "timeout", "{wait}");
        let table = records
            .iter()
            .find(|record| record.message() == "operations in flight")
            .ok_or("the timeout published the table")?;
        let table: serde_json::Value = serde_json::from_str(table.fields())?;
        assert_eq!(table["reason"], "worker_queue_timeout", "{table}");
        let listed: serde_json::Value =
            serde_json::from_str(table["operations"].as_str().ok_or("operations")?)?;
        assert!(
            listed.as_array().into_iter().flatten().any(|entry| {
                entry["kind"] == "held"
                    && entry["lock.name"] == super::WORKER_PERMIT_LOCK
                    && entry["parent"] == "index.build"
            }),
            "{table}"
        );
        Ok(())
    }

    /// A blocking operation that finds the worker semaphore closed ends its wait `refused`
    /// and records no hold, and the caller gets the read task error rather than a timeout.
    #[tokio::test]
    async fn a_closed_worker_semaphore_ends_the_wait_refused_and_holds_nothing() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let executor = BlockingExecutor::isolated(1, 1_000);
        executor.operations.close();
        let refusal =
            rift_tracing::traced!(component = "search", operation = "search.read", async {
                executor.run("closed operation", || Ok(())).await
            })
            .await
            .expect_err("a closed semaphore admits nothing");
        assert_eq!(refusal.slug(), errors::server::read_task::SLUG);
        drop(recorder);

        let records = drain.queued_records();
        let wait = records
            .iter()
            .find(|record| record.message() == "lock.wait")
            .ok_or("the wait closed with a record")?;
        let wait: serde_json::Value = serde_json::from_str(wait.fields())?;
        assert_eq!(wait["lock.name"], super::WORKER_PERMIT_LOCK, "{wait}");
        assert_eq!(wait["outcome"], "refused", "{wait}");
        assert!(
            records.iter().all(|record| record.message() != "lock.held"),
            "a refused wait records no hold"
        );
        Ok(())
    }

    #[tokio::test]
    async fn blocking_executor_preserves_work_error() {
        let executor = BlockingExecutor::isolated(1, 1_000);
        let error = executor
            .run(
                "refused operation",
                || -> Result<(), rift_error::RiftError> {
                    errors::server::read_unsupported()
                        .capability("probe")
                        .fail()
                },
            )
            .await
            .expect_err("work refusal must survive blocking executor");
        assert_eq!(error.slug(), errors::server::read_unsupported::SLUG);
    }

    #[tokio::test]
    async fn blocking_executor_runs_parallel_work_on_named_bounded_pool() {
        use rayon::prelude::IntoParallelIterator as _;
        use rayon::prelude::ParallelIterator as _;

        let configuration = rift_protocol::configuration::ServerConfiguration {
            num_workers: 2,
            ..Default::default()
        };
        let executor = BlockingExecutor::for_configuration(&configuration)
            .expect("accepted worker configuration must build pool");
        let workers = executor
            .run("pool worker count", || Ok(rayon::current_num_threads()))
            .await
            .expect("blocking work must run inside configured Rayon pool");
        assert_eq!(workers, 2, "configured Rayon pool must bound worker count");

        let names = executor
            .run("pool worker names", || {
                let names = (0..16)
                    .into_par_iter()
                    .map(|_| {
                        std::thread::current()
                            .name()
                            .expect("Rayon worker must have a name")
                            .to_owned()
                    })
                    .collect::<Vec<_>>();
                Ok(names)
            })
            .await
            .expect("parallel work must run inside configured Rayon pool");
        assert!(
            !names.is_empty() && names.iter().all(|name| name.starts_with("rift-index-")),
            "every parallel task must run on a named configured worker: {names:?}"
        );
    }

    #[tokio::test]
    async fn blocking_executor_classifies_worker_panic_as_join_failure() {
        let executor = BlockingExecutor::isolated(1, 1_000);
        let error = executor
            .run(
                "panicking operation",
                || -> Result<(), rift_server::RiftError> { panic!("test blocking worker panic") },
            )
            .await
            .expect_err("worker panic must become task failure");
        assert_eq!(error.slug(), errors::server::read_task::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "operation" && value == "panicking operation" })
        );
        assert!(
            error
                .context()
                .any(|(key, value)| key == "detail" && value.contains("panic"))
        );
        executor
            .run("operation after panic", || Ok(()))
            .await
            .expect("panicked worker must release its capacity permit");
    }

    #[tokio::test]
    async fn blocking_executor_classifies_closed_queue() {
        let executor = BlockingExecutor::isolated(1, 1_000);
        executor.operations.close();
        let error = executor
            .run("closed queue operation", || Ok(()))
            .await
            .expect_err("closed semaphore must fail acceptance");
        assert_eq!(error.slug(), errors::server::read_task::SLUG);
    }

    /// A collection reads the blocking pool's available and used permits, until the
    /// executor drops.
    #[tokio::test]
    async fn a_collection_reads_the_worker_permits() -> TestResult {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let executor = BlockingExecutor::isolated(2, 1_000);
        let held = Arc::clone(&executor.operations).acquire_owned().await?;
        let snapshot = recorder.metrics();
        let permits = |state| {
            snapshot
                .find(
                    "worker_pool.permit.count",
                    &[("worker_pool.permit.state", state)],
                )
                .map(|series| series.value().clone())
        };
        assert_eq!(
            permits("available"),
            Some(rift_tracing::SeriesValue::Sum(1.0))
        );
        assert_eq!(permits("used"), Some(rift_tracing::SeriesValue::Sum(1.0)));
        drop(held);
        drop(executor);
        assert!(
            recorder
                .metrics()
                .find(
                    "worker_pool.permit.count",
                    &[("worker_pool.permit.state", "available")],
                )
                .is_none(),
            "a dropped executor reports no permit"
        );
        Ok(())
    }

    /// A tool call's `mcp.request` span carries the MCP method, the tool, and the
    /// workspace root, so every record inside it names, through its `root_span`, the
    /// workspace the routing log drain files it under.
    #[tokio::test]
    async fn a_tool_call_request_span_names_its_method_tool_and_workspace() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, server) = Box::pin(fixture()).await?;
        let root = super::absolute_root(directory.path())?;
        let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server must initialize");
            service.waiting().await.expect("server must stop cleanly");
        });
        let client = ().serve(client_transport).await?;
        client
            .call_tool(
                CallToolRequestParams::new("symbols")
                    .with_arguments(arguments(&json!({"name": "beacon"}))?),
            )
            .await?;
        client.cancel().await?;
        server_task.await?;
        drop(recorder);

        let records = drain.queued_records();
        let completed = records
            .iter()
            .find(|record| record.message() == "tool request completed")
            .ok_or("the event inside the request span is captured")?;
        let fields: serde_json::Value = serde_json::from_str(completed.fields())?;
        let request = &fields["root_span"];
        assert_eq!(request["name"], "mcp.request", "{fields}");
        assert_eq!(
            request["fields"]["mcp.method.name"], "tools/call",
            "{fields}"
        );
        assert_eq!(request["fields"]["gen_ai.tool.name"], "symbols", "{fields}");
        assert_eq!(
            request["fields"]["workspace"],
            root.display().to_string(),
            "{fields}"
        );
        Ok(())
    }

    /// Every request the server answers lands in `mcp.server.operation.duration` under its
    /// method, its tool, and how it ended: a tool answered with `isError` as `tool_error`,
    /// a refused read under its JSON-RPC code. Initialize names the requested protocol version;
    /// later requests name the negotiated version. Each names the TCP transport.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one session drives every recorded method before the snapshot is read"
    )]
    async fn each_answered_request_records_its_server_operation_duration() -> TestResult {
        use crate::metrics::tests::recorded;

        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (_directory, server, id) = Box::pin(canonical_fixture()).await?;
        let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server must initialize");
            service.waiting().await.expect("server must stop cleanly");
        });
        let requested_version = rmcp::ClientHandler::get_info(&()).protocol_version;
        let client = ().serve(client_transport).await?;
        let negotiated_version = client
            .peer_info()
            .ok_or("initialize must advertise server information")?
            .protocol_version
            .clone();
        client.list_all_tools().await?;
        client.list_all_resources().await?;
        client.list_all_resource_templates().await?;
        client
            .call_tool(
                CallToolRequestParams::new("symbols")
                    .with_arguments(arguments(&json!({"fqdn": id}))?),
            )
            .await?;
        let refused = client
            .call_tool(
                CallToolRequestParams::new("search")
                    .with_arguments(arguments(&json!({"query": ""}))?),
            )
            .await?;
        assert_eq!(refused.is_error, Some(true));
        let unpublished = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new(
                "rift://unpublished",
            ))
            .await;
        assert!(unpublished.is_err(), "an unpublished URI is refused");
        client
            .send_request(rmcp::model::ClientRequest::PingRequest(
                rmcp::model::PingRequest {
                    method: rmcp::model::PingRequestMethod,
                    extensions: rmcp::model::Extensions::default(),
                },
            ))
            .await?;
        client.cancel().await?;
        server_task.await?;

        let snapshot = recorder.metrics();
        let name = "mcp.server.operation.duration";
        let version = ("mcp.protocol.version", negotiated_version.as_str());
        let transport = ("network.transport", "tcp");
        assert_eq!(
            recorded(
                &snapshot,
                name,
                &[
                    ("mcp.method.name", "initialize"),
                    ("mcp.protocol.version", requested_version.as_str()),
                    transport,
                ]
            ),
            1,
            "initialize: {snapshot:?}"
        );
        for method in [
            "ping",
            "tools/list",
            "resources/list",
            "resources/templates/list",
        ] {
            assert_eq!(
                recorded(
                    &snapshot,
                    name,
                    &[("mcp.method.name", method), version, transport]
                ),
                1,
                "{method}: {snapshot:?}"
            );
        }
        assert_eq!(
            recorded(
                &snapshot,
                name,
                &[
                    ("mcp.method.name", "tools/call"),
                    ("gen_ai.tool.name", "symbols"),
                    version,
                    transport,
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
                    ("gen_ai.tool.name", "search"),
                    ("error.type", "tool_error"),
                    version,
                    transport,
                ],
            ),
            1
        );
        let refused_reads: u64 = snapshot
            .series()
            .iter()
            .filter(|series| {
                let labels = series.labels();
                series.name() == name
                    && labels.contains(&("mcp.method.name", "resources/read"))
                    && labels.iter().any(|(key, _)| *key == "error.type")
                    && labels.contains(&version)
                    && labels.contains(&transport)
            })
            .map(|series| match series.value() {
                rift_tracing::SeriesValue::Buckets { count, .. } => *count,
                _ => 0,
            })
            .sum();
        assert_eq!(refused_reads, 1, "{snapshot:?}");
        Ok(())
    }

    #[tokio::test]
    async fn client_lists_the_surface_and_calls_the_read_tools() -> TestResult {
        let (_directory, server, id) = canonical_fixture().await?;
        let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server must initialize");
            service.waiting().await.expect("server must stop cleanly");
        });
        let client = ().serve(client_transport).await?;
        let tools = client.list_all_tools().await?;

        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.name.as_ref())
                .collect::<Vec<_>>(),
            ["edges", "facets", "feedback", "flows", "search", "symbols"]
        );
        assert!(tools.iter().all(|tool| tool.output_schema.is_some()));

        let symbol = client
            .call_tool(
                CallToolRequestParams::new("symbols")
                    .with_arguments(arguments(&json!({"fqdn": id}))?),
            )
            .await?;
        let structured = symbol
            .structured_content
            .ok_or("symbols must return structured content")?;
        let structured = &structured["symbols"][0];
        assert!(structured.get("outcome").is_none());
        assert_eq!(structured["symbol"]["name"], "beacon");
        assert_eq!(structured["symbol"]["fqdn"], serde_json::to_value(&id)?);
        let declarations = structured["declarations"]
            .as_array()
            .ok_or("declaration array")?;
        assert_eq!(declarations.len(), 1);
        assert_eq!(declarations[0]["path"], "lib.rs");
        assert_eq!(declarations[0]["source"]["text"], "pub fn beacon() {}");
        assert_eq!(
            declarations[0]["range"],
            json!({"start": 0, "end": "pub fn beacon() {}".len()})
        );
        assert!(structured.get("view").is_none());
        assert!(structured["revision"].as_str().is_some());

        let search = client
            .call_tool(
                CallToolRequestParams::new("search").with_arguments(arguments(&json!({
                    "query": "SELECT ?symbol { ?symbol a :Symbol ; :name 'beacon' }"
                }))?),
            )
            .await?;
        let structured = search
            .structured_content
            .ok_or("search must return structured content")?;
        assert_eq!(structured["answer"]["result"], "bindings");
        assert_eq!(
            structured["answer"]["bindings"],
            json!([{"symbol": {"type":"iri", "value":id}}])
        );

        let facets = client
            .call_tool(
                CallToolRequestParams::new("facets")
                    .with_arguments(arguments(&json!({"fqdn": id}))?),
            )
            .await?;
        let structured = facets
            .structured_content
            .ok_or("facets must return structured content")?;
        let structured = &structured["symbols"][0];
        let item = &structured["declarations"][0];
        assert_eq!(item["kind"], json!("function_item"), "{structured}");
        assert!(item.get("declaration").is_none(), "{structured}");
        assert_eq!(item["span"], item["source"]["span"], "{structured}");
        assert_eq!(item["source"]["text"], "pub fn beacon() {}");
        assert_eq!(structured["fqdn"], json!(id), "{structured}");
        assert!(structured.get("facets").is_none());

        assert_eq!(item["syntax"][0]["index"], 0, "{structured}");
        assert_eq!(item["syntax"][0]["facet"], item["span"], "{structured}");
        assert_eq!(item["syntax"][0]["source"], item["source"]["text"]);
        for field in ["path", "position", "scope", "syntax"] {
            let request = json!({"fqdn": id, field: true});
            let response = client
                .call_tool(
                    CallToolRequestParams::new("facets").with_arguments(arguments(&request)?),
                )
                .await?;
            assert_eq!(response.is_error, Some(true), "{field}: {response:?}");
        }
        client.cancel().await?;
        server_task.await?;
        Ok(())
    }

    #[tokio::test]
    async fn initialize_schema_digest_matches_the_canonical_served_tool_list() -> TestResult {
        let (_directory, server) = fixture().await?;
        let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server must initialize");
            service.waiting().await.expect("server must stop cleanly");
        });
        let client = ().serve(client_transport).await?;
        let mut advertised = client.list_all_tools().await?;
        advertised.sort_by(|left, right| left.name.cmp(&right.name));

        let schema_document = crate::schema::schema_document();
        let schema_digest =
            data_encoding::HEXLOWER.encode(&Sha256::digest(schema_document.as_bytes()));
        let peer_info = client
            .peer_info()
            .ok_or("initialize must advertise server information")?;
        let initialize = serde_json::to_value(peer_info)?;
        let identity: ProductIdentity =
            serde_json::from_value(initialize["_meta"]["sh.volar/rift"].clone())?;
        assert_eq!(
            identity.schema_digest, schema_digest,
            "initialize must name the digest of the canonical served tool document"
        );

        let document: serde_json::Value = serde_json::from_str(&schema_document)?;
        let exported = document["tools"]
            .as_array()
            .ok_or("exported document must carry a tools array")?;

        assert_eq!(exported.len(), advertised.len());
        for (entry, tool) in exported.iter().zip(&advertised) {
            assert_eq!(entry["name"], json!(tool.name));
            assert_eq!(entry["description"], json!(tool.description));
            assert_eq!(entry["input_schema"], json!(tool.input_schema));
            assert_eq!(entry["output_schema"], json!(tool.output_schema));
        }

        client.cancel().await?;
        server_task.await?;
        Ok(())
    }

    /// `matched_by` names the columns that placed each hit: a documentation hit on the
    /// declaration whose doc comment carried a term, a content hit on the text file whose
    /// bytes carried the others, and a name hit on the declaration the caller named.
    ///
    /// "replace all units" is also a query the precise phase cannot answer - no document
    /// carries all three terms, `scale_value`'s doc comment supplies "units" alone and
    /// `guide.txt` supplies "replace" and "all" - so the widened phase is what places
    /// either hit. Neither reaches the answer through the identifier ranking: the query
    /// is not identifier-shaped and none of its tokens splits into words, so that
    /// ranking extracts no candidate at all.
    #[tokio::test]
    async fn retrieval_matched_by_names_the_column_that_placed_each_hit() -> TestResult {
        let directory = tempfile::tempdir()?;
        let lib_rs = "/// Converts a raw measurement into base units.\npub fn scale_value(value: f64) -> f64 {\n    value * 2.0\n}\n";
        fs::write(directory.path().join("lib.rs"), lib_rs)?;
        let guide_txt = "This document explains how to replace all safely.\n";
        fs::write(directory.path().join("guide.txt"), guide_txt)?;
        super::hermetic_workspace(directory.path(), "")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server must initialize");
            service.waiting().await.expect("server must stop cleanly");
        });
        let client = ().serve(client_transport).await?;

        // The population lane runs the run's first pass off the request path, so `build`
        // returned before the tier could answer. Poll for the file hit under a bound: the
        // same pass carries the symbol hit asserted below.
        let structured = search_until_hit(client.peer(), "replace all units", "guide.txt").await?;
        let results = structured["results"]
            .as_array()
            .ok_or("results must be an array")?;

        // `guide.txt` carries the terms in its own bytes and declares nothing, so the
        // file-content column is the only one that could have placed it.
        let file_hit = results
            .iter()
            .find(|hit| {
                hit["hit"]["target"] == "documentation" && hit["path"] == json!("guide.txt")
            })
            .ok_or_else(|| format!("guide.txt documentation hit missing: {structured:#}"))?;
        assert_eq!(file_hit["matched_by"], json!(["content"]));

        // "units" appears in `scale_value`'s doc comment and in no name of its own, so the
        // documentation column is what carried the query into this declaration. Its source
        // is stored once, in `lib.rs`'s file row, and a body match never adds a column to a
        // declaration already placed, so `content` does not ride along.
        let symbol_hit = results
            .iter()
            .find(|hit| {
                hit["hit"]["target"] == "symbol" && hit["hit"]["symbol"]["name"] == "scale_value"
            })
            .ok_or_else(|| format!("scale_value doc-comment hit missing: {structured:#}"))?;
        assert_eq!(symbol_hit["matched_by"], json!(["documentation"]));

        // The declaration's own name places the same declaration under a name hit.
        let named = search_until_hit(client.peer(), "scale_value", "lib.rs").await?;
        let name_hit = named["results"]
            .as_array()
            .ok_or("results must be an array")?
            .iter()
            .find(|hit| {
                hit["hit"]["target"] == "symbol" && hit["hit"]["symbol"]["name"] == "scale_value"
            })
            .ok_or_else(|| format!("scale_value name hit missing: {named:#}"))?;
        assert_eq!(
            name_hit["matched_by"][0],
            json!("name"),
            "the declaration's own name places it first among the matched columns: \
             {name_hit:#}"
        );

        client.cancel().await?;
        server_task.await?;
        Ok(())
    }

    /// Corrupt index bytes refuse startup and stay in place for inspection.
    #[tokio::test]
    async fn build_refuses_and_preserves_a_corrupt_database() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let state_directory = directory.path().join(".rift");
        fs::create_dir_all(&state_directory)?;
        let database_path = state_directory.join("index");
        let corrupt = b"not a sqlite database";
        fs::write(&database_path, corrupt)?;
        super::hermetic_workspace(directory.path(), "")?;

        let error = RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default())
            .await
            .expect_err("corrupt index refuses startup");
        assert_eq!(error.slug(), errors::index::database_failed::SLUG);
        assert_eq!(fs::read(database_path)?, corrupt);
        Ok(())
    }

    /// Corrupt metrics bytes refuse startup and stay in place for inspection.
    #[tokio::test]
    async fn build_refuses_and_preserves_a_corrupt_metrics_database() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let state_directory = directory.path().join(".rift");
        fs::create_dir_all(&state_directory)?;
        let metrics_path = state_directory.join("metrics");
        let corrupt = b"not a sqlite database";
        fs::write(&metrics_path, corrupt)?;
        super::hermetic_workspace(directory.path(), "")?;

        let error = RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default())
            .await
            .expect_err("corrupt metrics refuse startup");
        assert_eq!(error.slug(), errors::index::database_failed::SLUG);
        assert_eq!(fs::read(metrics_path)?, corrupt);
        Ok(())
    }

    /// `build` returns before the lexical lane's first transaction ends and before the
    /// population lane runs the run's first pass.
    ///
    /// Awaiting either inside `build` held the first answer on a real workspace: the
    /// population pass for around fifteen seconds, and a whole lexical replace of every
    /// unit for longer than the freshness deadline. The caller sees the fix directly: the
    /// first search a freshly built server answers is answered, ranked by the store when
    /// its transaction has landed and by identifier matching with the warning naming the
    /// revision when it has not, and a later search is ranked by the store.
    ///
    /// `max_chunk` at its enforced minimum against a megabyte of text is what puts a
    /// thousand lexical units in that transaction, so it is real work next to the one
    /// in-process call that follows `build`.
    #[tokio::test]
    async fn build_answers_before_the_store_holds_its_tree() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("guide.txt"),
            "the earlier guide covers every legacy sensor ".repeat(24_000),
        )?;
        super::hermetic_workspace(directory.path(), "[search.text]\nmax_chunk = \"1kb\"\n")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;

        let revision = server
            .published
            .read()
            .await
            .current
            .reads
            .tree_revision()
            .to_owned();
        let first = run_search(&server, "legacy sensor").await?;
        if store_ranked(&first) {
            let first = serde_json::to_value(&first)?;
            assert!(
                hit_paths(&first).contains(&"guide.txt"),
                "the store-ranked first answer hits the text file: {first:#}"
            );
        } else {
            assert!(
                first.results.is_empty(),
                "identifier matching has no declaration for the prose query: {first:#?}"
            );
            let detail = first
                .warnings
                .iter()
                .find_map(|warning| match warning {
                    ReadWarning::LexicalRankingUnavailable { detail } => Some(detail.clone()),
                    _ => None,
                })
                .ok_or("an unranked first answer names the commit that has not landed")?;
            assert!(
                detail.contains(&format!("still committing tree revision {revision}")),
                "{detail}"
            );
        }
        let ranked = search_after_population(&server, "legacy sensor").await?;
        assert!(
            !ranked.results.is_empty(),
            "the committed unit set is searchable: {ranked:#?}"
        );
        Ok(())
    }

    /// Asserts a completed tool error: `isError`, no structured content, and one text
    /// block whose first line names the failure class.
    /// Returns that text.
    fn assert_error_result(result: &CallToolResult, code: &str) -> TestResult<String> {
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.structured_content, None);
        let [block] = result.content.as_slice() else {
            return Err("a completed error carries one content block".into());
        };
        let text = block.as_text().ok_or("the block is text")?.text.clone();
        assert_eq!(
            text.lines().next(),
            Some(format!("error - {}", code.replace('_', " ")).as_str()),
            "{text}"
        );
        assert!(!text.contains("phase"), "{text}");
        Ok(text)
    }

    /// Calls one tool through a client and returns the completed result.
    ///
    /// The population lane's first pass is waited for before the call, so a refusal is
    /// read from a server whose store already holds the served tree rather than from one
    /// still committing it. Nothing writes into the fixture, so the store stays stamped
    /// for the call that follows.
    async fn failing_call(
        arguments_value: &serde_json::Value,
        tool: &'static str,
    ) -> TestResult<CallToolResult> {
        let (_directory, server) = Box::pin(fixture()).await?;
        Box::pin(search_after_population(&server, "beacon")).await?;
        let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let service = server
                .serve(server_transport)
                .await
                .expect("server must initialize");
            service.waiting().await.expect("server must stop cleanly");
        });
        let client = ().serve(client_transport).await?;
        let result = client
            .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments(arguments_value)?))
            .await;
        client.cancel().await?;
        server_task.await?;
        Ok(result?)
    }

    #[tokio::test]
    async fn client_rejects_empty_search_query_with_typed_wire_error() -> TestResult {
        let result = failing_call(&json!({"query": ""}), "search").await?;
        assert_error_result(&result, "invalid_request")?;
        assert_eq!(
            result
                .meta
                .as_ref()
                .and_then(|meta| meta.0.get("rift/error"))
                .and_then(|failure| failure["identity"].as_str()),
            Some("rift.search.query_syntax_invalid")
        );
        Ok(())
    }

    #[tokio::test]
    async fn client_rejects_zero_result_limit_as_invalid_request() -> TestResult {
        let (_directory, server, id) = canonical_fixture().await?;
        let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let service = server.serve(server_transport).await?;
            service.waiting().await?;
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        });
        let client = ().serve(client_transport).await?;
        let result = client
            .call_tool(
                CallToolRequestParams::new("symbols")
                    .with_arguments(arguments(&json!({"fqdn": id, "max_results": 0}))?),
            )
            .await?;
        client.cancel().await?;
        server_task.await?.map_err(std::io::Error::other)?;
        let text = assert_error_result(&result, "invalid_request")?;
        assert_eq!(
            text,
            "error - invalid request\n\
             the request does not match the documented form: field max_results, \
             violation expected 1..=10000, received 0; \
             correct the reported field and resend the request\n"
        );
        Ok(())
    }

    /// A member sent in the wrong shape names its field and an accepted example.
    #[tokio::test]
    async fn a_member_in_the_wrong_shape_is_refused_by_name_with_an_example() -> TestResult {
        let result = failing_call(&json!({"query": ["ASK {}"]}), "search").await?;
        let text = assert_error_result(&result, "invalid_request")?;
        assert!(text.contains("field query"), "{text}");
        assert!(
            text.contains("example ") && text.contains("SELECT"),
            "{text}"
        );
        assert!(text.contains("tool search"), "{text}");
        Ok(())
    }

    /// A member the tool does not serve names the accepted fields and a complete example.
    #[tokio::test]
    async fn an_unserved_member_is_refused_by_naming_the_served_ones() -> TestResult {
        let result =
            failing_call(&json!({"query": "ASK {}", "path": "src/lib.rs"}), "search").await?;
        let text = assert_error_result(&result, "invalid_request")?;
        assert!(
            text.contains("accepted include, language, max_results, page, query, revision"),
            "{text}"
        );
        assert!(text.contains("tool search"), "{text}");
        assert!(text.contains("example {"), "{text}");
        assert!(
            !text.contains("unknown field") && !text.contains("struct"),
            "{text}"
        );
        Ok(())
    }

    /// A closed set's member names the values it takes.
    #[tokio::test]
    async fn a_value_outside_a_closed_set_is_refused_by_listing_the_set() -> TestResult {
        let result =
            failing_call(&json!({"query": "ASK {}", "language": "cypher"}), "search").await?;
        let text = assert_error_result(&result, "invalid_request")?;
        assert!(text.contains("example \"sparql\""), "{text}");
        assert!(text.contains("field language"), "{text}");
        assert!(text.contains("tool search"), "{text}");
        assert!(!text.contains("unknown variant"), "{text}");
        Ok(())
    }

    #[tokio::test]
    async fn symbols_and_edges_refuse_unknown_registry_as_invalid_params() -> TestResult {
        for tool in ["symbols", "edges"] {
            let result = failing_call(
                &json!({
                    "fqdn": "rift://symbol/npm/example/~/typescript/example#parse",
                    "registry": "registry.example/team"
                }),
                tool,
            )
            .await?;
            let text = assert_error_result(&result, "invalid_request")?;
            assert_eq!(
                result
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.0.get("rift/error"))
                    .and_then(|failure| failure["identity"].as_str()),
                Some("rift.mcp.parameter_invalid")
            );
            assert!(text.contains("field registry"), "{text}");
            assert!(text.contains(&format!("tool {tool}")), "{text}");
        }
        Ok(())
    }

    /// A tool name the router does not hold is a protocol failure: the JSON-RPC error stays.
    #[tokio::test]
    async fn an_unknown_tool_stays_a_json_rpc_error() -> TestResult {
        let error = failing_call(&json!({}), "no_such_tool")
            .await
            .expect_err("an unknown tool must be a protocol error");
        let Some(ServiceError::McpError(data)) = error.downcast_ref::<ServiceError>() else {
            return Err(format!("expected a JSON-RPC error, got {error:?}").into());
        };
        assert_eq!(data.code, ErrorCode::INVALID_PARAMS);
        assert!(data.message.contains("tool not found"), "{data:?}");
        Ok(())
    }

    /// Every served tool's input schema carries an authored example, at its
    /// root and on every object a caller can address inside it.
    ///
    /// A refusal shows the caller an example of the value it should have sent,
    /// read from this schema. An object with no example leaves the caller with
    /// the example of whatever holds it, which is the defect this gate exists
    /// to keep out.
    #[test]
    fn every_served_input_schema_carries_an_example_for_every_object() {
        for tool in crate::schema::tool_listing() {
            let schema = serde_json::Value::Object(tool.input_schema.as_ref().clone());
            assert!(
                schema.get("examples").is_some_and(|examples| examples
                    .as_array()
                    .is_some_and(|examples| !examples.is_empty())),
                "tool {} states no example request",
                tool.name
            );
            let definitions = schema
                .get("$defs")
                .and_then(serde_json::Value::as_object)
                .into_iter()
                .flatten();
            for (name, definition) in definitions {
                if definition.get("properties").is_none() {
                    continue;
                }
                assert!(
                    definition.get("examples").is_some_and(|examples| examples
                        .as_array()
                        .is_some_and(|examples| !examples.is_empty())),
                    "tool {}: {name} states no example value",
                    tool.name
                );
            }
        }
    }

    #[tokio::test]
    async fn reads_fail_fast_after_watcher_failure() -> TestResult {
        let (_directory, server) = fixture().await?;
        let _ = server.validation.observe_watch_failure();
        let error = search_symbols(&server, "beacon")
            .await
            .expect_err("a failed watcher must refuse current reads");
        assert!(
            error.message.contains("filesystem watcher failed"),
            "unexpected refusal: {error:?}"
        );
        Ok(())
    }

    /// Bound on one read that must answer without waiting for a rebuild; the readiness
    /// budget a waiting read spends is far longer.
    const UNWAITED_READ_MAX: Duration = Duration::from_secs(5);

    /// A server whose index supervisor is not running and whose watcher watches no path, so
    /// the observations and the failure a test records are the only ones the published state
    /// sees. The invalidation receiver stays open so an observation still lands.
    struct UnsupervisedServer {
        server: RiftMcp,
        context: crate::validation::IndexSupervisorContext,
        _invalidations: tokio::sync::mpsc::Receiver<()>,
    }

    fn captured_rust_traversal_metadata(root: &std::path::Path) -> TestResult {
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n[lib]\npath = \"lib.rs\"\n",
        )?;
        Ok(())
    }

    fn captured_python_traversal_metadata(root: &std::path::Path) -> TestResult {
        fs::write(
            root.join("pyproject.toml"),
            "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['service','main']\n",
        )?;
        Ok(())
    }

    fn captured_traversal_seed(reads: &rift_server::ReadService, name: &str) -> TestResult<String> {
        let params = serde_json::from_value(json!({"name": name, "scope": "local"}))?;
        let answer = reads.lookup_symbol(&params)?;
        let mut exact = answer.hits.iter().filter(|hit| hit.symbol.name == name);
        let hit = exact.next().ok_or("captured seed declaration")?;
        assert!(exact.next().is_none(), "one exact fixture seed");
        let identity = hit
            .symbol
            .fqdn
            .as_ref()
            .ok_or("captured seed has an established identity")?;
        let parsed = rift_protocol::identity::SymbolFqdn::parse(identity.as_str())?;
        assert_eq!(
            parsed.namespace(),
            rift_protocol::identity::SymbolNamespace::Local
        );
        assert_eq!(parsed.as_str(), identity.as_str());
        Ok(identity.as_str().to_owned())
    }

    async fn unsupervised_fixture() -> TestResult<(tempfile::TempDir, UnsupervisedServer)> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = unsupervised_server(directory.path()).await?;
        Ok((directory, assembled))
    }

    /// Assembles a server over `root` with a watcher on no path.
    ///
    /// A native watcher dropped after assembly would still have watched the initial build,
    /// and on Windows its drop only asks the watch thread to stop, so a report of the
    /// fixture's own writes could land in either window.
    async fn unsupervised_server(root: &std::path::Path) -> TestResult<UnsupervisedServer> {
        let super::AssembledServer {
            server,
            watcher: _,
            invalidations,
            context,
        } = RiftMcp::assemble_settled(
            super::absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await?;
        Ok(UnsupervisedServer {
            server,
            context,
            _invalidations: invalidations,
        })
    }

    #[tokio::test]
    async fn engine_reference_capture_rejects_source_and_configuration_movement() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        captured_rust_traversal_metadata(directory.path())?;
        super::hermetic_workspace(
            directory.path(),
            "[languages.rust.lsp]\ncommand = 'missing-engine'\n",
        )?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let published = Arc::clone(&server.published.read().await.current);
        assert!(server.engine_tree_matches(&published).await?);
        fs::write(directory.path().join("lib.rs"), "pub fn later() {}\n")?;
        assert!(!server.engine_tree_matches(&published).await?);
        let resolved = super::ResolvedWorkspace::current(Arc::clone(&published), Duration::ZERO);
        let seed = captured_traversal_seed(&published.reads, "beacon")?;
        for facets in [json!(["calls"]), json!(["implements"])] {
            let mut request = json!({"traversal": {
                "seed": seed,
                "direction": "in", "depth": 1
            }});
            request["traversal"]["kinds"] = facets;
            let indexed = serde_json::from_value(request)?;
            assert!(
                server
                    .engine_references(
                        &resolved,
                        &indexed,
                        RequestDeadline::starting(Duration::from_secs(30))
                    )
                    .await?
                    .is_some(),
                "an indexed traversal must not recapture source for unused engine references"
            );
        }
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        assert!(server.engine_tree_matches(&published).await?);
        super::hermetic_workspace(directory.path(), "[languages.rust]\nenabled = false\n")?;
        assert!(!server.engine_tree_matches(&published).await?);
        Ok(())
    }

    #[tokio::test]
    async fn incoming_traversal_without_an_engine_keeps_its_indexed_snapshot() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        captured_rust_traversal_metadata(directory.path())?;
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let published = Arc::clone(&server.published.read().await.current);
        let seed = captured_traversal_seed(&published.reads, "beacon")?;
        fs::write(directory.path().join("lib.rs"), "pub fn later() {}\n")?;
        let params = serde_json::from_value(json!({"traversal": {
            "seed": seed,
            "direction": "in", "kinds": ["references"], "depth": 1
        }}))?;
        let resolved = super::ResolvedWorkspace::current(published, Duration::ZERO);
        assert!(
            server
                .engine_references(
                    &resolved,
                    &params,
                    RequestDeadline::starting(Duration::from_secs(30))
                )
                .await?
                .is_some(),
            "no selected engine leaves the indexed read unchanged"
        );
        Ok(())
    }

    /// A walk reserves the larger of a tenth of the request budget and twice the
    /// request-time capture, held at the budget, which leaves the walk no wait at all.
    #[tokio::test]
    async fn a_walk_reserves_the_larger_of_a_tenth_and_twice_the_capture() {
        let deadline = RequestDeadline::starting(Duration::from_secs(30));
        let reserve = |capture| deadline.at() - deadline.walk_end(capture);
        assert_eq!(reserve(Duration::ZERO), Duration::from_secs(3));
        assert_eq!(
            reserve(Duration::from_millis(1_500)),
            Duration::from_secs(3)
        );
        assert_eq!(
            reserve(Duration::from_millis(1_501)),
            Duration::from_millis(3_002)
        );
        assert_eq!(reserve(Duration::from_secs(14)), Duration::from_secs(28));
        assert_eq!(
            reserve(Duration::from_secs(20)),
            Duration::from_secs(30),
            "a reserve past the budget is held at the budget"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn graph_engine_waits_reserve_each_remaining_phase() {
        let budget = Duration::from_secs(1);
        let started = tokio::time::Instant::now();
        let deadline = RequestDeadline::starting(budget);
        let capture = Duration::from_millis(80);
        let engine_read = deadline.graph_walk_end(capture);
        let cleanup = engine_read + super::ENGINE_READ_GRACE;
        let revalidation = cleanup + capture * super::WALK_CAPTURE_RESERVE_FACTOR;
        assert_eq!(engine_read - started, Duration::from_millis(690));
        assert_eq!(deadline.at() - revalidation, Duration::from_millis(100));
        assert_eq!(deadline.at() - started, budget);
        assert_eq!(deadline.graph_walk_end(budget), started);
    }

    #[tokio::test]
    async fn a_graph_query_spending_its_whole_budget_keeps_the_deadline_error() -> TestResult {
        use rift_protocol::query::{QueryLanguage, QueryParams};

        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "[server]\nreadiness_timeout = '1s'\n")?;
        let mut assembled = unsupervised_server(directory.path()).await?;
        assembled.server.blocking = super::BlockingExecutor::isolated(1, 2_000);
        let permit = Arc::clone(&assembled.server.blocking.operations)
            .acquire_owned()
            .await?;
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let result = assembled
            .server
            .graph_query(QueryParams {
                language: QueryLanguage::Sparql,
                query: "ASK {}".to_owned(),
                ..Default::default()
            })
            .await;
        let Err(failure) = result else {
            return Err("an unavailable graph worker must exhaust the request deadline".into());
        };
        assert!(format!("{failure:?}").contains("rift.search.query_deadline_exceeded"));
        let budget = Duration::from_secs(1);
        let elapsed = started.elapsed();
        // Tokio rounds a timer's deadline up to the next millisecond tick.
        assert!(
            (budget..=budget + Duration::from_millis(1)).contains(&elapsed),
            "the paused request expired after {elapsed:?}"
        );
        drop(permit);
        Ok(())
    }

    /// A `sh` engine that answers `initialize`, announces work it never ends, and answers
    /// every later request with no location, so a walk reads it analyzing on every attempt.
    #[cfg(unix)]
    const ANALYZING_ENGINE: &str = r#"frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}' ;;
    *'"method":"exit"'*)
      exit 0 ;;
    *'"id":'[0-9]*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}" ;;
  esac
done
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn graph_engine_wait_cut_keeps_captured_calls_and_typed_usage_warning() -> TestResult {
        use rift_protocol::query::{QueryLanguage, QueryParams, QueryReadResult};
        use rift_protocol::read::ReadWarning;
        use rift_protocol::search_read::SearchUnavailable;
        use rift_protocol::symbol_read::SymbolUnavailableReason;

        let engine = tempfile::tempdir()?;
        let script = engine.path().join("engine.sh");
        let analyzing = ANALYZING_ENGINE.replace(
            r#"referencesProvider\":true"#,
            r#"referencesProvider\":true,\"callHierarchyProvider\":true"#,
        );
        fs::write(&script, analyzing)?;
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub struct Worker;\npub fn beacon() {}\npub fn caller() { beacon(); }\n",
        )?;
        captured_rust_traversal_metadata(directory.path())?;
        super::hermetic_workspace(
            directory.path(),
            &format!(
                "[server]\nreadiness_timeout = '1s'\n[languages.rust.lsp]\ncommand = ['sh', {}]\n",
                serde_json::to_string(&script)?
            ),
        )?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let published = Arc::clone(&server.published.read().await.current);
        let worker = captured_traversal_seed(&published.reads, "Worker")?;
        let root = directory.path().canonicalize()?;
        server.force_capture_after(Duration::from_millis(180), move |current| {
            captured_tree(&root, current)
        });
        for (whole_inventory, query) in [
            (true, "SELECT ?s ?t { ?s :calls ?t }".to_owned()),
            (
                false,
                format!("SELECT ?usage {{ <{worker}> :usages ?usage }}"),
            ),
        ] {
            let result = server
                .graph_query(QueryParams {
                    language: QueryLanguage::Sparql,
                    query,
                    ..Default::default()
                })
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0
                .result;
            let warnings = match result {
                QueryReadResult::Results(answer) if whole_inventory => answer.warnings,
                QueryReadResult::Unavailable(SearchUnavailable::Unavailable {
                    reason: SymbolUnavailableReason::InsufficientCoverage,
                    warnings,
                    ..
                }) if !whole_inventory => warnings,
                result => return Err(format!("unexpected graph result: {result:?}").into()),
            };
            assert!(warnings.iter().any(|warning| matches!(warning,
                ReadWarning::EngineAnalysisUnavailable { detail, .. }
                    if detail.contains("readiness_timeout"))));
        }
        server.engine_pool().await.shutdown().await;
        Ok(())
    }

    /// Gives the first capture its normal answer and makes a second capture outlast any
    /// budget these cases set.
    #[cfg(unix)]
    fn delay_inventory_revalidation(server: &RiftMcp, root: std::path::PathBuf) {
        let hook = Arc::downgrade(&server.forced_capture.0);
        server.force_capture(move |current| {
            let deferred_root = root.clone();
            let deferred =
                move |current: &super::PublishedWorkspace| captured_tree(&deferred_root, current);
            *hook
                .upgrade()
                .expect("the server still holds its capture")
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((Arc::new(deferred), Duration::from_secs(60)));
            captured_tree(&root, current)
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inventory_readiness_refusal_keeps_calls_at_the_accepted_revision() -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryParams, QueryReadResult, RdfTerm};
        use rift_protocol::read::ReadWarning;
        use rift_protocol::search_read::SearchUnavailable;
        use rift_protocol::symbol_read::SymbolUnavailableReason;

        let calls = "SELECT ?s ?t { ?s :calls ?t }";
        for (explicit, query, partial_rows) in [
            (false, calls, true),
            (true, calls, true),
            (false, "ASK { ?s :calls ?t . FILTER(?s = ?t) }", false),
            (false, "SELECT (COUNT(?s) AS ?n) { ?s :calls ?t }", false),
        ] {
            let engine = tempfile::tempdir()?;
            let script = engine.path().join("engine.sh");
            let analyzing = ANALYZING_ENGINE.replace("referencesProvider", "callHierarchyProvider");
            // The requested publication is already accepted when the engine starts.
            fs::write(
                &script,
                format!("printf '%s\\n' 'pub fn later() {{}}' > \"$1\"\n{analyzing}"),
            )?;
            let directory = tempfile::tempdir()?;
            let source = directory.path().join("lib.rs");
            fs::write(
                &source,
                "pub fn beacon() {}\npub fn caller() { beacon(); }\n",
            )?;
            captured_rust_traversal_metadata(directory.path())?;
            super::hermetic_workspace(
                directory.path(),
                &format!(
                    concat!(
                        "[server]\nreadiness_timeout = '1s'\n",
                        "[languages.rust.lsp]\ncommand = ['sh', {}, {}]\n",
                    ),
                    serde_json::to_string(&script)?,
                    serde_json::to_string(&source)?,
                ),
            )?;
            let assembled = unsupervised_server(directory.path()).await?;
            let server = &assembled.server;
            let published = Arc::clone(&server.published.read().await.current);
            let revision = published.reads.served_revision()?;
            let from = captured_traversal_seed(&published.reads, "caller")?;
            let to = captured_traversal_seed(&published.reads, "beacon")?;
            delay_inventory_revalidation(server, directory.path().canonicalize()?);
            let result = server
                .graph_query(QueryParams {
                    query: query.to_owned(),
                    revision: explicit.then(|| revision.clone()),
                    ..Default::default()
                })
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0
                .result;
            assert_eq!(fs::read_to_string(&source)?, "pub fn later() {}\n");
            let warnings = match result {
                QueryReadResult::Results(result) if partial_rows => {
                    assert_eq!(result.revision.as_ref(), Some(&revision));
                    assert!(
                        matches!(&result.answer, QueryAnswer::Bindings { bindings, .. }
                            if bindings.len() == 1
                                && bindings[0].get("s") == Some(&RdfTerm::Iri { value: from })
                                && bindings[0].get("t") == Some(&RdfTerm::Iri { value: to }))
                    );
                    result.warnings
                }
                QueryReadResult::Unavailable(SearchUnavailable::Unavailable {
                    reason: SymbolUnavailableReason::InsufficientCoverage,
                    warnings,
                    ..
                }) if !partial_rows => warnings,
                result => return Err(format!("unexpected graph result: {result:?}").into()),
            };
            assert!(warnings.iter().any(|warning| matches!(
                warning,
                ReadWarning::EngineAnalysisUnavailable { detail, .. }
                    if detail.contains("readiness_timeout")
            )));
            server.engine_pool().await.shutdown().await;
        }
        Ok(())
    }

    /// A `sh` engine serving call hierarchy over `lib.rs` that reads ready at once: the
    /// declaration at any position is prepared as `caller` and calls nothing.
    #[cfg(unix)]
    const READY_CALLS_ENGINE: &str = r#"frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in *'"uri":"'*) uri=${body#*\"uri\":\"}; uri=${uri%%\"*} ;; *) uri= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"callHierarchyProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}'
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"end"}}}' ;;
    *'"method":"$/cancelRequest"'*) ;;
    *'"method":"textDocument/prepareCallHierarchy"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"name\":\"caller\",\"kind\":12,\"uri\":\"$uri\",\"range\":{\"start\":{\"line\":1,\"character\":0},\"end\":{\"line\":1,\"character\":29}},\"selectionRange\":{\"start\":{\"line\":1,\"character\":7},\"end\":{\"line\":1,\"character\":13}}}]}" ;;
    *'"method":"exit"'*)
      exit 0 ;;
    *'"id":'[0-9]*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}" ;;
  esac
done
"#;

    /// A graph query whose tree check outlasts the budget after its engine answered still
    /// answers inside it, from the captured calls: the engine's facts cannot be served
    /// unchecked, and the request does not wait for that check up to its own deadline.
    #[cfg(unix)]
    #[tokio::test]
    async fn inventory_revalidation_past_the_budget_answers_the_captured_calls() -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryParams, QueryReadResult, RdfTerm};
        use rift_protocol::read::ReadWarning;

        let engine = tempfile::tempdir()?;
        let script = engine.path().join("engine.sh");
        fs::write(&script, READY_CALLS_ENGINE)?;
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon() {}\npub fn caller() { beacon(); }\n",
        )?;
        captured_rust_traversal_metadata(directory.path())?;
        super::hermetic_workspace(
            directory.path(),
            &format!(
                concat!(
                    "[server]\nreadiness_timeout = '3s'\n",
                    "[languages.rust.lsp]\nsettle_delay = '10ms'\ncommand = ['sh', {}]\n",
                ),
                serde_json::to_string(&script)?,
            ),
        )?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let published = Arc::clone(&server.published.read().await.current);
        let from = captured_traversal_seed(&published.reads, "caller")?;
        let to = captured_traversal_seed(&published.reads, "beacon")?;
        let calls = || QueryParams {
            query: "SELECT ?s ?t { ?s :calls ?t }".to_owned(),
            ..Default::default()
        };
        // The engine starts and settles outside the timed request, whose budget then holds
        // the warm engine's few exchanges and the check that never ends.
        let QueryReadResult::Results(warm) = server
            .graph_query(calls())
            .await
            .map_err(|failure| format!("the warming query must answer: {failure:?}"))?
            .0
            .result
        else {
            return Err("the warming query must answer rows".into());
        };
        assert!(
            !warm
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::EngineAnalysisUnavailable { .. })),
            "the engine answers the warming query: {:?}",
            warm.warnings
        );
        published.engine_inventory.clear().await;
        delay_inventory_revalidation(server, directory.path().canonicalize()?);
        let result = server
            .graph_query(calls())
            .await
            .map_err(|failure| format!("the query must answer inside its budget: {failure:?}"))?
            .0
            .result;
        let QueryReadResult::Results(result) = result else {
            return Err(format!("unexpected graph result: {result:?}").into());
        };
        assert!(
            matches!(&result.answer, QueryAnswer::Bindings { bindings, .. }
                if bindings.len() == 1
                    && bindings[0].get("s") == Some(&RdfTerm::Iri { value: from })
                    && bindings[0].get("t") == Some(&RdfTerm::Iri { value: to })),
            "{:?}",
            result.answer
        );
        assert!(
            result.warnings.iter().any(|warning| matches!(
                warning,
                ReadWarning::EngineAnalysisUnavailable { language: Some(_), detail }
                    if detail.contains("checked against the captured tree")
            )),
            "{:?}",
            result.warnings
        );
        server.engine_pool().await.shutdown().await;
        Ok(())
    }

    /// A traversal whose tree check takes a third of the 3 s budget still answers inside
    /// it: the walk reserves twice the request-time capture, so the check after a walk
    /// that waited out its engine fits before the deadline. Three such captures alone
    /// spend the whole budget, which is what a check before the walk cost.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_walk_leaves_room_for_a_slow_tree_check_after_it() -> TestResult {
        const CAPTURE: Duration = Duration::from_secs(1);
        let engine = tempfile::tempdir()?;
        let script = engine.path().join("engine.sh");
        fs::write(&script, ANALYZING_ENGINE)?;
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon() {}\n\npub fn caller() {\n    beacon();\n}\n",
        )?;
        captured_rust_traversal_metadata(directory.path())?;
        super::hermetic_workspace(
            directory.path(),
            &format!(
                "[server]\nreadiness_timeout = \"3s\"\n\n\
                 [languages.rust.lsp]\ncommand = [\"sh\", \"{}\"]\n",
                script.display()
            ),
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let published = Arc::clone(&server.published.read().await.current);
        let seed = captured_traversal_seed(&published.reads, "beacon")?;
        let params = serde_json::from_value(json!({"traversal": {
            "seed": seed
        }}))?;
        let resolved = super::ResolvedWorkspace::current(published, Duration::ZERO);
        let started = server
            .engine_references(
                &resolved,
                &params,
                RequestDeadline::starting(Duration::ZERO),
            )
            .await?
            .ok_or("the original tree must still match")?;
        let warnings = serde_json::to_value(started.warnings())?;
        assert_eq!(
            warnings[0]["code"], "engine_analysis_unavailable",
            "{warnings}"
        );
        assert!(server.engine_pool().await.runs_an_engine());
        let root = directory.path().to_path_buf();
        server.force_capture_after(CAPTURE, move |current| captured_tree(&root, current));
        let answer = server
            .answered_search(Parameters(params))
            .await
            .map_err(|refusal| format!("the walk must answer inside the budget: {refusal:?}"))?
            .0;
        let warnings = serde_json::to_value(&answer.warnings)?;
        assert_eq!(
            warnings[0]["code"], "engine_analysis_unavailable",
            "{warnings}"
        );
        server.engine_pool().await.shutdown().await;
        Ok(())
    }

    /// An engine walk checks the tree once, after it ends: the request-time capture that
    /// resolved the publication already matched the tree, so none runs before the walk.
    #[tokio::test]
    async fn an_engine_walk_captures_the_tree_once_after_it_ends() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("service.py"),
            "def serve(port: int) -> int:\n    return port\n",
        )?;
        fs::write(
            directory.path().join("main.py"),
            "from service import serve\n\ndef caller() -> int:\n    return serve(8080)\n",
        )?;
        captured_python_traversal_metadata(directory.path())?;
        super::hermetic_workspace(
            directory.path(),
            "[languages.python.lsp]\nembedded = 'ty'\nretry = { attempts = 2, delay = '1ms', delay_limit = '1ms' }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let deadline = server.request_deadline().await;
        let resolved = server
            .published_workspace(rift_protocol::error::ErrorPhase::Read, deadline)
            .await?;
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&captures);
        let root = directory.path().to_path_buf();
        server.force_capture(move |current| {
            counted.fetch_add(1, Ordering::SeqCst);
            captured_tree(&root, current)
        });
        let seed = captured_traversal_seed(&resolved.published.reads, "serve")?;
        let params = serde_json::from_value(json!({"target": "symbol", "traversal": {
            "seed": seed,
            "direction": "in", "kinds": ["references"], "depth": 1
        }}))?;
        let references = server
            .engine_references(&resolved, &params, deadline)
            .await?;
        assert!(references.is_some(), "the tree did not move under the walk");
        assert_eq!(
            captures.load(Ordering::SeqCst),
            1,
            "one capture decides the walk's answer, after the walk"
        );
        server.engine_pool().await.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn engine_reference_recapture_uses_the_changed_publication() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("service.py"),
            "def serve(port: int) -> int:\n    return port\n",
        )?;
        fs::write(
            directory.path().join("main.py"),
            "def caller() -> int:\n    return 0\n",
        )?;
        captured_python_traversal_metadata(directory.path())?;
        super::hermetic_workspace(
            directory.path(),
            "[languages.python.lsp]\nembedded = 'ty'\nretry = { attempts = 2, delay = '1ms', delay_limit = '1ms' }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let deadline = server.request_deadline().await;
        let resolved = server
            .published_workspace(rift_protocol::error::ErrorPhase::Read, deadline)
            .await?;
        let before = resolved.published.revision;
        let seed = captured_traversal_seed(&resolved.published.reads, "serve")?;
        let params = serde_json::from_value(json!({"target": "symbol", "traversal": {
            "seed": seed,
            "direction": "in", "kinds": ["references"], "depth": 1
        }}))?;
        fs::write(
            directory.path().join("main.py"),
            "from service import serve\n\ndef caller() -> int:\n    return serve(8080)\n",
        )?;
        assert!(
            server
                .engine_references(
                    &resolved,
                    &params,
                    RequestDeadline::starting(Duration::from_secs(30))
                )
                .await?
                .is_none(),
            "the captured publication predates the new caller"
        );
        let (current, _, references) = tokio::time::timeout_at(
            deadline.at(),
            server.current_tree_references(resolved, None, &params, deadline),
        )
        .await
        .map_err(|_| "reference recapture exceeded the request deadline")??;
        assert_ne!(
            current.published.revision, before,
            "the loop captures the changed publication"
        );
        let answer = current.published.reads.search_with_references(
            &params,
            &StoreAnswer::identifier_only(),
            &references,
        )?;
        let rendered = serde_json::to_value(answer)?;
        let names = rendered["results"]
            .as_array()
            .ok_or("reference results")?
            .iter()
            .map(|hit| hit["hit"]["symbol"]["name"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, [Some("main"), Some("caller")], "{rendered:#}");
        server.engine_pool().await.shutdown().await;
        Ok(())
    }

    /// Writes a second declaration into the fixture's `lib.rs`, observes that path
    /// `events` times, and records one rebuild failure at the epoch the last observation
    /// reached.
    async fn fail_rebuild_after_events(
        root: &std::path::Path,
        server: &RiftMcp,
        events: u64,
    ) -> TestResult<u64> {
        fs::write(
            root.join("lib.rs"),
            "pub fn beacon() {}\npub fn lantern() {}\n",
        )?;
        fail_rebuild_after_observing(server, "lib.rs", events).await
    }

    /// Observes `path` `events` times and records one rebuild failure at the epoch the
    /// last observation reached.
    async fn fail_rebuild_after_observing(
        server: &RiftMcp,
        path: &str,
        events: u64,
    ) -> TestResult<u64> {
        let mut epoch = 0;
        for _event in 0..events {
            epoch = server
                .validation
                .observe_paths([CoreProjectPath::new(path)?])
                .map_err(|error| format!("observation must land: {error:?}"))?;
        }
        record_failure_at(server, epoch).await?;
        Ok(epoch)
    }

    /// Records one rebuild failure at `epoch`, the one the last observation reached.
    async fn record_failure_at(server: &RiftMcp, epoch: u64) -> TestResult {
        let published = Arc::clone(&server.published);
        let validation = Arc::clone(&server.validation);
        let recorded = tokio::task::spawn_blocking(move || {
            record_rebuild_failure(
                &published,
                &validation,
                epoch,
                errors::server::read_unavailable()
                    .operation("test rebuild")
                    .detail("injected failure")
                    .error(),
            )
        })
        .await?;
        assert!(
            recorded,
            "the failure must be recorded at the observed epoch"
        );
        Ok(())
    }

    /// The one `stale_index` warning `warnings` carries.
    fn stale_index_of(warnings: &[ReadWarning]) -> TestResult<(&str, &str, &str)> {
        let stale = warnings.iter().filter_map(|warning| match warning {
            ReadWarning::StaleIndex {
                index_tree_revision,
                captured_tree_revision,
                detail,
            } => Some((
                index_tree_revision.0.as_str(),
                captured_tree_revision.0.as_str(),
                detail.as_str(),
            )),
            _ => None,
        });
        let found: Vec<_> = stale.collect();
        match found.as_slice() {
            [one] => Ok(*one),
            _ => Err(format!("exactly one stale_index warning is carried: {warnings:?}").into()),
        }
    }

    #[tokio::test]
    async fn a_shared_git_workspace_refuses_a_read_behind_the_observed_epoch() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let init = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(root)
            .status()?;
        assert!(init.success(), "initialize the Git workspace fixture");
        let db = root.join(".git/.rift/index");
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(root, "")?;
        let assembled = RiftMcp::assemble_settled(
            super::absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            Some(crate::WorkspaceStorage::open(root).await?),
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await?;
        let server = &assembled.server;
        assert!(
            server
                .published
                .read()
                .await
                .current
                .reads
                .has_git_repository(),
            "the fixture must be recognized as a Git checkout"
        );
        assert!(db.is_file());
        let current = run_search(server, "beacon").await?;
        assert!(
            !current.results.is_empty(),
            "a current Git snapshot answers"
        );
        fail_rebuild_after_events(root, server, 1).await?;
        let failure = tokio::time::timeout(UNWAITED_READ_MAX, run_search(server, "beacon")).await?;
        assert!(
            failure.is_err(),
            "a Git read cannot succeed from the older snapshot"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_read_under_a_rebuild_failure_at_the_observed_epoch_answers_stale() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let epoch = fail_rebuild_after_events(directory.path(), server, 3).await?;
        assert_eq!(epoch, 3);

        let answer = tokio::time::timeout(UNWAITED_READ_MAX, run_search(server, "beacon"))
            .await
            .map_err(|_| "a read under a recorded failure must not wait")??;

        assert!(!answer.results.is_empty(), "the published snapshot answers");
        let (index, captured, detail) = stale_index_of(&answer.warnings)?;
        assert_eq!(
            index,
            server.published.read().await.current.reads.tree_revision()
        );
        assert_eq!(
            captured.len(),
            index.len(),
            "both digests take the wire form"
        );
        assert_ne!(
            captured, index,
            "the captured tree is ahead of the snapshot"
        );
        assert!(
            detail.contains("filesystem epoch 3 failed and the tree is at epoch 3"),
            "{detail}"
        );
        assert!(
            detail.contains(&format!(
                "served from the snapshot at tree revision {index} rather than the captured \
                 tree revision {captured}"
            )),
            "{detail}"
        );
        assert!(detail.contains("injected failure"), "{detail}");
        assert!(
            detail.contains("the next filesystem event retries"),
            "{detail}"
        );
        Ok(())
    }

    /// A gate the history task meets before each commit's analysis: the first meeting
    /// is announced, and every meeting holds its blocking thread until the test opens
    /// the gate.
    struct HeldAnalysis {
        reached: Option<std::sync::mpsc::Receiver<()>>,
        open: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl HeldAnalysis {
        fn new() -> (Self, crate::history::AnalysisGate) {
            let (announce, reached) = std::sync::mpsc::channel();
            let announce = std::sync::Mutex::new(Some(announce));
            let open = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
            let held = Arc::clone(&open);
            let gate: crate::history::AnalysisGate = Arc::new(move || {
                if let Some(announce) = announce.lock().expect("the announcer lock").take() {
                    announce
                        .send(())
                        .expect("the test waits for the announcement");
                }
                let (lock, signal) = &*held;
                let mut opened = lock.lock().expect("the gate lock");
                while !*opened {
                    opened = signal.wait(opened).expect("the gate lock");
                }
            });
            (
                Self {
                    reached: Some(reached),
                    open,
                },
                gate,
            )
        }

        /// Waits until the task meets the gate for the first time.
        async fn reached(&mut self) -> TestResult {
            let reached = self
                .reached
                .take()
                .ok_or("the first meeting is awaited once")?;
            tokio::task::spawn_blocking(move || reached.recv_timeout(Duration::from_secs(30)))
                .await?
                .map_err(|_| "the history task never reached its first analysis")?;
            Ok(())
        }

        /// Opens the gate for every meeting from now on.
        fn release(&self) {
            let (lock, signal) = &*self.open;
            *lock.lock().expect("the gate lock") = true;
            signal.notify_all();
        }
    }

    impl Drop for HeldAnalysis {
        fn drop(&mut self) {
            self.release();
        }
    }

    /// One complete `symbols` for `beacon` with its history.
    async fn beacon_history(server: &RiftMcp) -> TestResult<rift_protocol::read::SymbolHistory> {
        let published = current_publication(server).await;
        let id = captured_traversal_seed(&published.reads, "beacon")?;
        let params = serde_json::from_value(json!({
            "fqdn": id, "include": ["history"]
        }))?;
        let answer = tokio::time::timeout(
            UNWAITED_READ_MAX,
            server.symbols(Parameters(params), rmcp::model::Extensions::new()),
        )
        .await
        .map_err(|_| "a history read waits on no fill")??
        .0
        .symbols
        .remove(0);
        let rift_protocol::mcp_symbol::SymbolResult::Found(found) = answer else {
            return Err(format!("canonical beacon must be found: {answer:?}").into());
        };
        let rift_protocol::mcp_symbol::FoundSymbol {
            symbol,
            declarations,
            history,
            warnings,
            ..
        } = *found;
        assert_eq!(
            symbol
                .fqdn
                .as_ref()
                .map(rift_protocol::read::SymbolFqdn::as_str),
            Some(id.as_str())
        );
        assert_eq!(declarations.len(), 1);
        assert!(
            !warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::LocalIndexPreparing { .. })),
            "{warnings:#?}"
        );
        let declaration = declarations
            .into_iter()
            .next()
            .ok_or("beacon declaration")?;
        assert_eq!(
            declaration
                .binding
                .path
                .as_ref()
                .map(|path| path.0.as_str()),
            Some("lib.rs")
        );
        assert_eq!(
            (
                declaration.binding.range.start,
                declaration.binding.range.end
            ),
            (0, "pub fn beacon() {}".len() as u64)
        );
        Ok(history.ok_or("the symbol carries its history")?)
    }

    #[tokio::test]
    async fn requests_answer_while_the_history_task_is_held_mid_batch() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        captured_rust_traversal_metadata(directory.path())?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        rift_history::fixture::commit_all(directory.path(), "introduce beacon");
        let (mut held, gate) = HeldAnalysis::new();
        let assembled = RiftMcp::assemble_settled(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            super::workspace_watcher,
            LexicalLane::spawn,
            Some(gate),
        )
        .await?;
        let server = assembled.supervised().await;
        held.reached().await?;
        wait_for_complete_publication(&server).await?;

        let lagging = beacon_history(&server).await?;
        let search: SearchParams = serde_json::from_value(json!({"query": "beacon"}))?;
        let searched = tokio::time::timeout(
            UNWAITED_READ_MAX,
            server.answered_search(Parameters(search)),
        )
        .await
        .map_err(|_| "a search waits on no fill")??
        .0;

        assert!(
            !lagging.complete,
            "the store holds nothing while the task is held"
        );
        assert!(lagging.edges.is_empty());
        assert!(!searched.results.is_empty(), "{searched:#?}");

        held.release();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let filled = loop {
            let history = beacon_history(&server).await?;
            if history.complete {
                break history;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("the store never caught up with the served commit".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let introductions = filled
            .edges
            .iter()
            .filter_map(|edge| match edge {
                rift_protocol::read::HistoryEdge::IntroducedIn { commit } => Some(commit),
                _ => None,
            })
            .collect::<Vec<_>>();
        let [commit] = introductions.as_slice() else {
            return Err(format!("one introduction expected: {:?}", filled.edges).into());
        };
        assert_eq!(commit.author.name, "Rift Fixture");
        // Cargo.toml contributes five declarations; rift.toml contributes the
        // dependencies table and its resolution setting.
        assert_eq!(
            filled.edges.len(),
            8,
            "one introduction and seven document co-changes"
        );
        assert!(filled.edges.iter().skip(1).all(|edge| matches!(
            edge,
            rift_protocol::read::HistoryEdge::CoChanges { commits: 1, .. }
        )));
        Ok(())
    }

    /// One search over the served server, as `params` names it.
    async fn searched(server: &RiftMcp, params: serde_json::Value) -> TestResult<SearchResult> {
        let params: SearchParams = serde_json::from_value(params)?;
        Ok(tokio::time::timeout(
            UNWAITED_READ_MAX,
            server.answered_search(Parameters(params)),
        )
        .await
        .map_err(|_| "a search waits on no fill")??
        .0)
    }

    /// A served project whose second retained revision removed `beacon_vanished`, indexed with both
    /// revisions retained, and the id of the first commit.
    async fn removed_beacon_server(
        root: &std::path::Path,
    ) -> TestResult<(super::AssembledServer, String)> {
        removed_file_server(root, "// kept\npub fn beacon_vanished() {}\n").await
    }

    /// A served project whose second retained revision removed `src/gone.rs`, first written
    /// as `gone`, indexed with both revisions retained, and the id of the first commit.
    pub(super) async fn removed_file_server(
        root: &std::path::Path,
        gone: &str,
    ) -> TestResult<(super::AssembledServer, String)> {
        rift_history::fixture::init(root);
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), "pub fn beacon_current() {}\n")?;
        fs::write(root.join("src/gone.rs"), gone)?;
        super::hermetic_workspace(root, "")?;
        rift_history::fixture::commit_all(root, "introduce beacons");
        let base = rift_history::Repository::open(root)?
            .resolve("HEAD")?
            .commit_id();
        fs::remove_file(root.join("src/gone.rs"))?;
        rift_history::fixture::commit_all(root, "remove a beacon");
        crate::index_management::sync(
            root,
            crate::identity::BuildCheckout::Unversioned,
            crate::index_management::SyncMode::Initial,
            2,
            &|_| {},
        )
        .await?;
        let assembled = RiftMcp::assemble_settled(
            super::absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            super::workspace_watcher,
            LexicalLane::spawn,
            None,
        )
        .await?;
        Ok((assembled, base))
    }

    /// A declaration a later retained revision removed answers after every current hit, marked by
    /// the retained revision that last held it, with the line and source of that commit's file.
    #[tokio::test]
    async fn a_removed_declaration_answers_after_current_hits_with_its_last_revision() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let (assembled, base) = removed_beacon_server(root).await?;
        let server = assembled.supervised().await;
        wait_for_complete_publication(&server).await?;
        server.lexical_committed().await?;

        let answer = searched(
            &server,
            json!({"query": "beacon", "target": "symbol", "include": {"source": true}}),
        )
        .await?;
        let names = answer
            .results
            .iter()
            .map(|hit| match &hit.hit {
                rift_protocol::read::SearchHitTarget::Symbol { symbol } => symbol.name.as_str(),
                _ => "",
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["beacon_current", "beacon_vanished"], "{answer:#?}");
        let (current, removed) = (&answer.results[0], &answer.results[1]);
        assert_eq!(current.last_revision, None);
        assert_eq!(
            removed.last_revision,
            Some(rift_protocol::revision::Revision::commit(&base)?)
        );
        assert_eq!(
            removed.matched_by,
            [rift_protocol::read::MatchedField::History]
        );
        assert_eq!(
            removed.path.as_ref().map(|path| path.0.as_str()),
            Some("src/gone.rs")
        );
        assert_eq!(removed.line, Some(2));
        assert_eq!(
            removed.source.as_deref(),
            Some("pub fn beacon_vanished() {}")
        );

        // A paths selector filters history rows by the path that held them.
        let selected = searched(
            &server,
            json!({"query": "beacon", "target": "symbol", "paths": {"include": ["src/lib.rs"]}}),
        )
        .await?;
        assert_eq!(selected.results.len(), 1, "{selected:#?}");
        assert!(
            selected
                .results
                .iter()
                .all(|hit| hit.last_revision.is_none())
        );

        // A search at an exact revision reads that revision alone.
        let head = rift_history::Repository::open(root)?
            .resolve("HEAD")?
            .commit_id();
        let revision = rift_protocol::revision::Revision::commit(&head)?;
        let exact = searched(
            &server,
            json!({"query": "beacon", "target": "symbol", "revision": revision}),
        )
        .await?;
        assert!(!exact.results.is_empty(), "{exact:#?}");
        assert!(exact.results.iter().all(|hit| hit.last_revision.is_none()));

        // A query nothing kept matches answers the served tree as before.
        let plain = searched(
            &server,
            json!({"query": "beacon_current", "target": "symbol"}),
        )
        .await?;
        assert_eq!(plain.results.len(), 1, "{plain:#?}");
        assert!(plain.results.iter().all(|hit| hit.last_revision.is_none()));
        Ok(())
    }

    /// A current declaration only the broad phase matches still ranks before a history
    /// hit the precise phase matches, and a path order puts history hits last.
    #[tokio::test]
    async fn history_hits_follow_broad_current_hits_and_every_path() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let (assembled, _) = removed_beacon_server(root).await?;
        let server = assembled.supervised().await;
        wait_for_complete_publication(&server).await?;
        server.lexical_committed().await?;
        let names = |answer: &SearchResult| {
            answer
                .results
                .iter()
                .map(|hit| match &hit.hit {
                    rift_protocol::read::SearchHitTarget::Symbol { symbol } => {
                        (symbol.name.clone(), hit.last_revision.is_some())
                    }
                    _ => (String::new(), hit.last_revision.is_some()),
                })
                .collect::<Vec<_>>()
        };

        // Only the removed declaration holds both terms; the current one holds one.
        let broad = searched(
            &server,
            json!({"query": "beacon vanished", "target": "symbol"}),
        )
        .await?;
        assert_eq!(
            names(&broad),
            [
                ("beacon_current".to_owned(), false),
                ("beacon_vanished".to_owned(), true)
            ],
            "{broad:#?}"
        );

        // src/gone.rs sorts before src/lib.rs, yet the history hit stays last.
        let by_path = searched(
            &server,
            json!({"query": "beacon", "target": "symbol", "order": "path"}),
        )
        .await?;
        assert_eq!(
            names(&by_path),
            [
                ("beacon_current".to_owned(), false),
                ("beacon_vanished".to_owned(), true)
            ],
            "{by_path:#?}"
        );
        Ok(())
    }

    /// One internal commit search for `beacon`.
    async fn beacon_commits(server: &RiftMcp) -> TestResult<SearchResult> {
        let params = serde_json::from_value(json!({"target": "commit", "query": "beacon"}))?;
        Ok(tokio::time::timeout(
            UNWAITED_READ_MAX,
            server.answered_search(Parameters(params)),
        )
        .await
        .map_err(|_| "a commit search waits on no fill")??
        .0)
    }

    /// While the history task is held before its first commit, a commit search answers
    /// nothing and says the store is filling, naming how many selected commits it holds;
    /// once the fill lands, the same search answers the commit and carries no warning.
    #[tokio::test]
    async fn a_commit_search_says_the_store_is_filling_until_the_fill_lands() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        rift_history::fixture::commit_all(directory.path(), "introduce beacon");
        let (mut held, gate) = HeldAnalysis::new();
        let assembled = RiftMcp::assemble_settled(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            super::workspace_watcher,
            LexicalLane::spawn,
            Some(gate),
        )
        .await?;
        let server = assembled.supervised().await;
        held.reached().await?;

        let filling = beacon_commits(&server).await?;

        assert!(filling.results.is_empty(), "{filling:#?}");
        let [
            ReadWarning::HistoryStoreFilling {
                analyzed, total, ..
            },
        ] = filling.warnings.as_slice()
        else {
            return Err(format!("one filling warning: {:?}", filling.warnings).into());
        };
        assert_eq!((*analyzed, *total), (0, 1));

        held.release();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let filled = loop {
            let answer = beacon_commits(&server).await?;
            if answer.warnings.is_empty() {
                break answer;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("the store never filled: {answer:#?}").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(filled.results.len(), 1, "{filled:#?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_working_tree_change_under_a_rebuild_failure_refuses_in_a_git_workspace() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        rift_history::fixture::commit_all(directory.path(), "introduce beacon");
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        fail_rebuild_after_events(directory.path(), server, 1).await?;

        // A Git workspace reads from the repository index, which never serves a known-old
        // snapshot as current: the read reports the recorded failure instead.
        let request = json!({"change": {"base": "HEAD", "head": {"kind": "working_tree"}}});
        let working_tree: SearchParams = serde_json::from_value(request)?;
        let refusal = tokio::time::timeout(
            UNWAITED_READ_MAX,
            server.answered_search(Parameters(working_tree)),
        )
        .await
        .map_err(|_| "a comparison under a recorded failure must not wait")?;
        let Err(refusal) = refusal else {
            return Err("a Git working-tree read refuses the old snapshot".into());
        };
        let refusal = format!("{refusal:?}");
        assert!(
            refusal.contains("rift.server.read_unavailable"),
            "{refusal}"
        );
        assert!(refusal.contains("injected failure"), "{refusal}");

        let committed: SearchParams = serde_json::from_value(json!({"change": {"base": "HEAD"}}))?;
        let answer = server.answered_search(Parameters(committed)).await?.0;
        assert!(
            stale_index_of(&answer.warnings).is_err(),
            "a committed head reads no publication: {answer:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_read_under_a_rebuild_failure_after_a_text_file_moved_names_the_recorded_files()
    -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        fs::write(directory.path().join("notes.txt"), "beacon notes\n")?;
        fail_rebuild_after_observing(server, "notes.txt", 1).await?;

        let answer = tokio::time::timeout(UNWAITED_READ_MAX, run_search(server, "beacon"))
            .await
            .map_err(|_| "a read under a recorded failure must not wait")??;

        assert!(!answer.results.is_empty(), "the published snapshot answers");
        let (index, captured, detail) = stale_index_of(&answer.warnings)?;
        assert_ne!(captured, index, "a text file moves the tree revision");
        assert!(
            detail.contains(&format!(
                "the tree is at epoch 1, so the answer was served from the snapshot at tree \
                 revision {index} rather than the captured tree revision {captured}: "
            )),
            "{detail}"
        );
        assert!(!detail.contains("the configuration file moved"), "{detail}");
        assert!(detail.contains("injected failure"), "{detail}");
        Ok(())
    }

    /// The configuration file is itself syntax-indexed unless the `[source]` policy leaves
    /// it out, so this workspace excludes it: a write to it then moves the configuration
    /// and no recorded file.
    #[tokio::test]
    async fn a_read_under_a_rebuild_failure_after_the_configuration_moved_names_the_file()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let excluding = "[source]\nexclude = [\"rift.toml\"]\n";
        super::hermetic_workspace(directory.path(), excluding)?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        super::hermetic_workspace(directory.path(), &format!("{excluding}# moved\n"))?;
        let epoch = server
            .validation
            .observe_whole_workspace()
            .map_err(|error| format!("observation must land: {error:?}"))?;
        record_failure_at(server, epoch).await?;

        let answer = tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(server, "beacon"))
            .await
            .map_err(|_| "a read under a recorded failure must not wait")??;

        assert_eq!(answer.results.len(), 1, "the published snapshot answers");
        let (index, captured, detail) = stale_index_of(&answer.warnings)?;
        assert_eq!(
            captured, index,
            "an excluded configuration file folds into no tree revision"
        );
        assert!(
            detail.contains(&format!(
                "every file still holds what tree revision {index} names, and the \
                 configuration file moved, so the answer was served from the published \
                 snapshot: "
            )),
            "{detail}"
        );
        assert!(!detail.contains("recorded files"), "{detail}");
        Ok(())
    }

    /// A request capture refuses while an import root the publication observed has another
    /// kind on disk: the publication resolved the package against the old one, so the read
    /// waits for the rebuild that observes the new one.
    #[tokio::test]
    async fn a_request_capture_refuses_after_an_import_root_moves() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("beacon"))?;
        fs::write(
            directory.path().join("beacon/__init__.py"),
            "def serve():\n    return 1\n",
        )?;
        fs::write(
            directory.path().join("pyproject.toml"),
            "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n",
        )?;
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let current = Arc::clone(&server.published.read().await.current);
        assert!(current.preparation.is_none());
        let entry = rift_protocol::read::ProjectPath("src".to_owned());
        assert_eq!(current.reads.build_paths().get(&entry), Some(&None));
        server.capture_tree(&current).await?;

        fs::create_dir(directory.path().join("src"))?;
        let refused = server
            .capture_tree(&current)
            .await
            .expect_err("the import root's kind moved");
        assert_eq!(refused.slug(), errors::server::read_unavailable::SLUG);
        assert!(
            refused
                .to_string()
                .contains("captured build paths changed during validation"),
            "{refused}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_capture_movement_names_the_recorded_files_and_the_configuration_file() -> TestResult
    {
        use super::CaptureMovement;

        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let current = Arc::clone(&server.published.read().await.current);
        let (matching, configuration) = server.capture_tree(&current).await?;
        let changes = matching.changes().clone();
        assert_eq!(
            CaptureMovement::from_changes(
                &changes,
                current.configuration.fingerprint != configuration
            ),
            None,
            "a capture matching its publication moved nothing"
        );
        assert_eq!(
            CaptureMovement::from_changes(
                &changes,
                current.configuration.fingerprint
                    != super::ConfigurationFingerprint::MissingOrUnreadable
            ),
            Some(CaptureMovement::Configuration)
        );

        fs::write(directory.path().join("notes.txt"), "beacon notes\n")?;
        let (with_text, configuration) = server.capture_tree(&current).await?;
        let changes = with_text.changes().clone();
        assert_eq!(
            CaptureMovement::from_changes(
                &changes,
                current.configuration.fingerprint != configuration
            ),
            Some(CaptureMovement::RecordedFiles)
        );
        assert_eq!(
            CaptureMovement::from_changes(
                &changes,
                current.configuration.fingerprint
                    != super::ConfigurationFingerprint::MissingOrUnreadable
            ),
            Some(CaptureMovement::RecordedFilesAndConfiguration)
        );
        assert_eq!(
            CaptureMovement::RecordedFilesAndConfiguration.clause(),
            "recorded files and the configuration file moved"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_read_under_a_rebuild_failure_behind_the_observed_epoch_answers_stale() -> TestResult
    {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        fail_rebuild_after_events(directory.path(), server, 3).await?;
        for _event in 0..2 {
            server
                .validation
                .observe_paths([CoreProjectPath::new("lib.rs")?])
                .map_err(|error| format!("observation must land: {error:?}"))?;
        }
        assert_eq!(server.validation.observed_epoch(), 5);

        let answer = tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(server, "beacon"))
            .await
            .map_err(|_| "a read under a recorded failure must not wait")??;

        assert_eq!(answer.results.len(), 1, "the published snapshot answers");
        let (_, _, detail) = stale_index_of(&answer.warnings)?;
        assert!(
            detail.contains("filesystem epoch 3 failed and the tree is at epoch 5"),
            "{detail}"
        );
        Ok(())
    }

    /// The dependency context read publishes the same index again at the same epoch, so a
    /// rebuild failure recorded while it was held still answers the read after it lands.
    #[tokio::test]
    async fn a_dependency_context_publication_keeps_a_recorded_rebuild_failure() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        let mut assembled = RiftMcp::assemble(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await?;
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        let reader = crate::validation::workspace_context_reader();
        assembled.context.context_reader =
            Arc::new(move |root, policy, dependencies, cancelled| {
                // Returns when the test releases it or drops the sender.
                let _released = held
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .recv();
                reader(root, policy, dependencies, cancelled)
            });
        crate::validation::prepare_initial_workspace(&assembled.context).await?;
        let server = &assembled.server;
        assert_eq!(
            current_publication(server)
                .await
                .reads
                .dependency_context_state(),
            rift_server::DependencyContextState::Pending
        );
        let failed = fail_rebuild_after_events(directory.path(), server, 1).await;
        drop(release);
        failed?;
        let known = known_context_publication(server).await?;
        assert_eq!(
            known.epoch, 0,
            "the context lands on the startup publication"
        );

        let answer = tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(server, "beacon"))
            .await
            .map_err(|_| "a read under a recorded failure must not wait")??;

        assert_eq!(answer.results.len(), 1, "the published snapshot answers");
        let (_, _, detail) = stale_index_of(&answer.warnings)?;
        assert!(detail.contains("injected failure"), "{detail}");
        Ok(())
    }

    #[tokio::test]
    async fn a_successful_rebuild_clears_the_stale_warning() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        fail_rebuild_after_events(directory.path(), server, 3).await?;
        stale_index_of(&run_search(server, "beacon").await?.warnings)?;

        let request = server.validation.take_pending();
        let capture = workspace_capture();
        let outcome = rebuild_workspace(&assembled.context, request, capture).await?;
        assert_eq!(outcome, RebuildOutcome::Published);

        let answer = run_search(server, "lantern").await?;
        assert!(
            !answer.results.is_empty(),
            "the fresh snapshot serves the declaration the failed rebuild missed"
        );
        assert!(
            !answer
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::StaleIndex { .. })),
            "a published rebuild clears the recorded failure: {:?}",
            answer.warnings
        );
        Ok(())
    }

    async fn shallow_unsupervised_fixture() -> TestResult<(tempfile::TempDir, UnsupervisedServer)> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "[source]\ndirectory_depth = 2\n")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let state = directory.path().join(".rift");
        fs::create_dir_all(&state)?;
        let modified = fs::metadata(directory.path())?.modified()?;
        let marker = state.join("capture-clock");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            fs::write(&marker, "timestamp probe")?;
            if fs::metadata(&marker)?.modified()? > modified {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err("filesystem timestamp did not advance".into());
            }
            std::thread::yield_now();
        }
        Ok((directory, assembled))
    }

    /// Waits until a marker under `.rift` is newer than `root` and every entry in it, so the
    /// startup capture can prove each fixture file old and a later capture reuse its digests.
    fn settle_capture_clock(root: &std::path::Path) -> TestResult {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;

        let state = root.join(".rift");
        fs::create_dir_all(&state)?;
        let mut paths = vec![root.to_path_buf()];
        for entry in fs::read_dir(root)? {
            let path = entry?.path();
            if path != state {
                paths.push(path);
            }
        }
        let marker = state.join("capture-clock");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            fs::write(&marker, "timestamp probe")?;
            let probe = fs::metadata(&marker)?;
            let mut settled = true;
            for path in &paths {
                let metadata = fs::metadata(path)?;
                #[cfg(unix)]
                let old_status =
                    (metadata.ctime(), metadata.ctime_nsec()) < (probe.ctime(), probe.ctime_nsec());
                #[cfg(not(unix))]
                let old_status = true;
                settled &= metadata.modified()? < probe.modified()? && old_status;
            }
            if settled {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err("filesystem timestamps did not advance beyond the fixture".into());
            }
            std::thread::yield_now();
        }
    }

    /// Whether the server's last capture lets the next one reuse its selection and records.
    fn reuses_unchanged_paths(server: &RiftMcp) -> bool {
        server
            .last_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .files
            .reuses_unchanged_paths()
    }

    /// A read that needs the dependency context does not wait for a context read that
    /// does not return: it answers within its budget from the complete publication, with
    /// the `dependency_context_pending` warning. Once the context is published the same
    /// read carries no warning. The same holds for a search of another scope, for an
    /// outgoing walk of scope `local`, and for the workspace map.
    #[tokio::test]
    async fn a_read_that_needs_the_pending_dependency_context_answers_with_its_warning()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        captured_rust_traversal_metadata(directory.path())?;
        super::hermetic_workspace(directory.path(), "")?;
        let mut assembled = RiftMcp::assemble(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await?;
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        let reader = crate::validation::workspace_context_reader();
        assembled.context.context_reader =
            Arc::new(move |root, policy, dependencies, cancelled| {
                // Returns when the test releases it or drops the sender.
                let _released = held
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .recv();
                reader(root, policy, dependencies, cancelled)
            });
        crate::validation::prepare_initial_workspace(&assembled.context).await?;
        let server = assembled.supervised().await;
        let read = || async {
            let params = serde_json::from_value(json!({
                "pattern": "beacon", "target": "symbol", "scope": "all"
            }))?;
            let answer = server
                .answered_search(Parameters(params))
                .await
                .map_err(rmcp::ErrorData::from)?
                .0;
            TestResult::Ok(answer)
        };
        let pending = |answer: &SearchResult| {
            answer
                .warnings
                .iter()
                .filter(|warning| matches!(warning, ReadWarning::DependencyContextPending))
                .count()
        };

        let seed = captured_traversal_seed(&current_publication(&server).await.reads, "beacon")?;
        let walk = || async {
            let params = serde_json::from_value(json!({"scope": "local", "traversal": {
                "seed": seed, "direction": "out", "kinds": ["references"], "depth": 1
            }}))?;
            let deadline = server.request_deadline().await;
            let resolved = server
                .search_workspace(&params, deadline)
                .await
                .map_err(rmcp::ErrorData::from)?;
            TestResult::Ok(usize::from(resolved.context_pending.is_some()))
        };
        let flows = || async {
            let params = serde_json::from_value(json!({"from": seed, "to": seed}))?;
            let answer = server
                .local_flows(&params)
                .await
                .map_err(rmcp::ErrorData::from)?;
            let pending = ReadWarning::DependencyContextPending;
            TestResult::Ok(usize::from(answer.warnings.contains(&pending)))
        };
        let pending_in_map = |published: &PublishedWorkspace| {
            published
                .workspace_map()
                .warnings
                .iter()
                .filter(|warning| matches!(warning, ReadWarning::DependencyContextPending))
                .count()
        };

        let budget = server.request_deadline().await.budget();
        let started = tokio::time::Instant::now();
        let during = read().await;
        let elapsed = started.elapsed();
        let walk_during = walk().await;
        let flows_during = flows().await;
        let map_during = pending_in_map(&*current_publication(&server).await);
        drop(release);
        let during = during?;
        assert_eq!(walk_during?, 1, "an outgoing local walk");
        assert_eq!(flows_during?, 1, "local flows");
        assert_eq!(map_during, 1, "the map of the pending publication");
        assert!(elapsed < budget, "elapsed={elapsed:?}, budget={budget:?}");
        assert_eq!(pending(&during), 1, "{during:?}");
        let other_warnings = during.warnings.len() - 1;

        let known = known_context_publication(&server).await?;
        assert_eq!(pending_in_map(&known), 0, "the map is built again");
        assert_eq!(walk().await?, 0, "an outgoing local walk");
        assert_eq!(flows().await?, 0, "local flows");
        let after = read().await?;
        assert_eq!(pending(&after), 0, "{after:?}");
        assert_eq!(after.warnings.len(), other_warnings, "{after:?}");
        Ok(())
    }

    /// The `[global]` table naming the fixture endpoint, then the configured `demo`
    /// release the fixture collection holds.
    fn package_configuration(endpoint: &str) -> String {
        format!(
            "[global]\nenabled = true\nendpoint = \"{endpoint}\"\nattempts = 1\n\
             request_timeout = \"1s\"\nconnect_timeout = \"100ms\"\n\n\
             [[dependencies.packages]]\nmanager = \"cargo\"\nregistry = \"crates.io\"\n\
             name = \"demo\"\nversion = \"1.0.0\"\n"
        )
    }

    /// A served workspace over the fixture global API whose dependency context is read
    /// by `reader`, supervised once its files are prepared.
    async fn package_server(
        root: &std::path::Path,
        endpoint: &str,
        reader: crate::validation::DependencyContextReader,
    ) -> TestResult<RiftMcp> {
        fs::write(root.join("lib.rs"), "pub fn local_beacon() {}\n")?;
        super::hermetic_workspace(root, &package_configuration(endpoint))?;
        let mut assembled = RiftMcp::assemble(
            super::absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await?;
        assembled.context.context_reader = reader;
        crate::validation::prepare_initial_workspace(&assembled.context).await?;
        Ok(assembled.supervised().await)
    }

    /// The warnings of the one entry a package `symbols` read answers. Symbol entries keep
    /// their warnings off the wire, for the server log, so the test reads them here.
    async fn package_symbol_read(server: &RiftMcp) -> TestResult<Vec<ReadWarning>> {
        use super::ReadAnswer as _;

        let id = super::global_api::collected_identity(
            super::global_api::SymbolFixture::Valid,
            "beacon",
        );
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(json!({"fqdn": id}))?;
        let mut answer = server
            .symbols(Parameters(params), rmcp::model::Extensions::new())
            .await
            .map_err(rmcp::ErrorData::from)?
            .0;
        let [entry] = answer.symbols.as_mut_slice() else {
            return Err("one package symbol answers one entry".into());
        };
        Ok(entry.warnings_mut().clone())
    }

    /// A package `symbols` read through the fixture global API warns
    /// `dependency_context_pending` while the context read is held, and not once the
    /// context is published.
    #[tokio::test]
    async fn a_package_read_warns_while_the_dependency_context_is_pending() -> TestResult {
        let fixture =
            super::global_api::GlobalFixture::start(super::global_api::SymbolFixture::Valid)
                .await?;
        let directory = tempfile::tempdir()?;
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        let reader = crate::validation::workspace_context_reader();
        let server = package_server(
            directory.path(),
            &fixture.endpoint,
            Arc::new(move |root, policy, dependencies, cancelled| {
                // Returns when the test releases it or drops the sender.
                let _released = held
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .recv();
                reader(root, policy, dependencies, cancelled)
            }),
        )
        .await?;

        let during = package_symbol_read(&server).await;
        drop(release);
        let during = during?;
        assert!(
            during.contains(&ReadWarning::DependencyContextPending),
            "{during:?}"
        );

        known_context_publication(&server).await?;
        let after = package_symbol_read(&server).await?;
        assert!(
            !after.contains(&ReadWarning::DependencyContextPending),
            "{after:?}"
        );
        Ok(())
    }

    /// After the context read fails, a package search through the fixture global API warns
    /// `package_context_degraded` with resolver `context`.
    #[tokio::test]
    async fn a_package_search_after_a_failed_context_read_names_the_context() -> TestResult {
        let fixture =
            super::global_api::GlobalFixture::start(super::global_api::SymbolFixture::Valid)
                .await?;
        let directory = tempfile::tempdir()?;
        let server = package_server(
            directory.path(),
            &fixture.endpoint,
            Arc::new(|_, _, _, _| {
                errors::server::read_unavailable()
                    .operation("dependency context")
                    .detail("the fixture reader fails")
                    .fail()
            }),
        )
        .await?;

        known_context_publication(&server).await?;
        let params = serde_json::from_value(json!({"query": "beacon", "scope": "global"}))?;
        let warnings = server
            .answered_search(Parameters(params))
            .await
            .map_err(rmcp::ErrorData::from)?
            .0
            .warnings;
        assert!(
            warnings.iter().any(|warning| matches!(
                warning,
                ReadWarning::PackageContextDegraded { resolver, .. } if resolver == "context"
            )),
            "{warnings:?}"
        );
        assert!(
            !warnings.contains(&ReadWarning::DependencyContextPending),
            "{warnings:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn complete_startup_capture_is_offered_to_the_first_symbols_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        captured_rust_traversal_metadata(directory.path())?;
        super::hermetic_workspace(directory.path(), "")?;
        settle_capture_clock(directory.path())?;
        let assembled = Box::pin(unsupervised_server(directory.path())).await?;
        let server = &assembled.server;
        let current = known_context_publication(server).await?;
        assert!(current.preparation.is_none());

        let configuration = &current.configuration;
        let (_, independent) = rift_index::capture_changes_with_languages(
            directory.path(),
            configuration.index_limits(WorkspaceIndexLimits::default())?,
            &configuration.source_visibility(),
            (
                &configuration.text_inclusion(),
                &configuration.language_file_selections(),
            ),
            current.reads.workspace_index(),
            &super::LastCapture::default(),
        )?;
        let offered = current
            .prepared_read_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|(_, capture)| Arc::clone(capture));
        if !independent.reuses_unchanged_paths() {
            assert!(
                offered.is_none(),
                "a capture without a boundary is never offered"
            );
            eprintln!(
                "skipped: {} has no verified status change time, so no capture can be reused",
                directory.path().display()
            );
            return Ok(());
        }
        let offered = offered.ok_or("the complete startup capture is offered")?;

        let id = captured_traversal_seed(&current.reads, "beacon")?;
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(json!({"fqdn": id}))?;
        let read = || server.symbols(Parameters(params.clone()), rmcp::model::Extensions::new());
        let first = read().await?.0;
        let [rift_protocol::mcp_symbol::SymbolResult::Found(found)] = first.symbols.as_slice()
        else {
            return Err(format!("one canonical beacon must be found: {first:?}").into());
        };
        let rift_protocol::mcp_symbol::FoundSymbol {
            symbol,
            declarations,
            warnings,
            ..
        } = found.as_ref();
        assert_eq!(
            symbol
                .fqdn
                .as_ref()
                .map(rift_protocol::read::SymbolFqdn::as_str),
            Some(id.as_str())
        );
        assert_eq!(declarations.len(), 1);
        assert!(
            !warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::StaleIndex { .. }))
        );
        assert!(
            current
                .prepared_read_capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
        {
            let recorded = server
                .last_capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(recorded.selection.is_some());
            assert!(!Arc::ptr_eq(&recorded.files, &offered));
            assert_eq!(
                recorded.files.read_paths(),
                0,
                "the first read checks the offered selection and reads no file again"
            );
        }
        let repeated = read().await?.0;
        assert_eq!(
            serde_json::to_value(first)?,
            serde_json::to_value(repeated)?
        );
        Ok(())
    }

    #[tokio::test]
    async fn unchanged_reads_do_not_walk_without_a_watcher_event() -> TestResult {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, assembled) = Box::pin(shallow_unsupervised_fixture()).await?;
        let server = &assembled.server;
        assert_eq!(search_symbols(server, "beacon").await?.results.len(), 1);
        let walks = recorder
            .metrics()
            .find("index.directory_walks", &[])
            .ok_or("initial capture walked")?
            .value()
            .clone();
        assert_eq!(search_symbols(server, "beacon").await?.results.len(), 1);
        let walked = recorder
            .metrics()
            .find("index.directory_walks", &[])
            .map(|series| series.value().clone());
        if reuses_unchanged_paths(server) {
            assert_eq!(walked, Some(walks));
        } else {
            assert_ne!(
                walked,
                Some(walks),
                "without a verified status change time every capture walks"
            );
        }

        let current = Arc::clone(&server.published.read().await.current);
        fs::create_dir_all(directory.path().join("uncaptured/empty/deep"))?;
        let unreported = server
            .capture_tree(&current)
            .await
            .expect_err("directory metadata invalidates selection without an event");
        assert_eq!(unreported.slug(), errors::index::workspace_too_deep::SLUG);
        server.validation.observe_whole_workspace()?;
        let observed = server
            .capture_tree(&current)
            .await
            .expect_err("directory observation invalidates selection");
        assert_eq!(observed.slug(), errors::index::workspace_too_deep::SLUG);
        Ok(())
    }

    #[tokio::test]
    async fn known_edits_reuse_selection_and_new_paths_or_watch_failure_walk() -> TestResult {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, assembled) = Box::pin(shallow_unsupervised_fixture()).await?;
        let server = &assembled.server;
        assert_eq!(search_symbols(server, "beacon").await?.results.len(), 1);
        let current = Arc::clone(&server.published.read().await.current);
        let walks = recorder
            .metrics()
            .find("index.directory_walks", &[])
            .ok_or("first capture walked")?
            .value()
            .clone();
        fs::write(directory.path().join("lib.rs"), "pub fn lantern() {}\n")?;
        let (edited, _) = server.capture_tree(&current).await?;
        assert!(!edited.is_current(), "{edited:?}");
        server
            .validation
            .observe_paths([CoreProjectPath::new("lib.rs")?])?;
        let (observed, _) = server.capture_tree(&current).await?;
        assert_eq!(observed, edited);
        let walked = recorder
            .metrics()
            .find("index.directory_walks", &[])
            .map(|series| series.value().clone());
        if reuses_unchanged_paths(server) {
            assert_eq!(walked, Some(walks));
        } else {
            assert_ne!(
                walked,
                Some(walks),
                "without a verified status change time every capture walks"
            );
        }

        fs::write(directory.path().join("added.rs"), "pub fn added() {}\n")?;
        server
            .validation
            .observe_paths([CoreProjectPath::new("added.rs")?])?;
        let (added, _) = server.capture_tree(&current).await?;
        assert!(added.get(&CoreProjectPath::new("added.rs")?).is_some());

        server.validation.observe_watch_failure()?;
        server.capture_tree(&current).await?;
        fs::write(
            directory.path().join("unreported.rs"),
            "pub fn unreported() {}\n",
        )?;
        let (failed_watch, _) = server.capture_tree(&current).await?;
        assert!(
            failed_watch
                .get(&CoreProjectPath::new("unreported.rs")?)
                .is_some()
        );
        Ok(())
    }

    /// Most one test waits for a request the bounded loop answers on its own.
    const RECONCILED_READ_MAX: std::time::Duration = std::time::Duration::from_secs(60);

    /// The capture a served request runs: every selected file compared with `current`
    /// under its accepted policy, and the configuration file's state.
    fn captured_tree(
        root: &std::path::Path,
        current: &super::PublishedWorkspace,
    ) -> Result<(super::TreeCapture, super::ConfigurationFingerprint), super::RiftError> {
        let limits = current
            .configuration
            .index_limits(WorkspaceIndexLimits::default())?;
        let visibility = current.configuration.source_visibility();
        let text_inclusion = current.configuration.text_inclusion();
        let languages = current.configuration.language_file_selections();
        let (captured, _) = rift_index::capture_changes_with_languages(
            root,
            limits,
            &visibility,
            (&text_inclusion, &languages),
            current.reads.workspace_index(),
            &super::LastCapture::default(),
        )?;
        Ok((captured, super::configuration_fingerprint(root)))
    }

    /// Forces every request's capture to rewrite `lib.rs` before it reads the tree, so no
    /// attempt ever captures the tree the publication it resolved was built for.
    fn capture_a_tree_that_keeps_moving(server: &RiftMcp, root: &std::path::Path) {
        let root = root.to_path_buf();
        let rounds = Arc::new(std::sync::atomic::AtomicU64::new(0));
        server.force_capture(move |current| {
            let round = rounds.fetch_add(1, Ordering::Relaxed);
            fs::write(
                root.join("lib.rs"),
                format!("pub fn beacon() {{ let value = {round}; }}\n"),
            )
            .expect("the fixture write must land");
            captured_tree(&root, current)
        });
    }

    #[test]
    fn a_behind_publication_names_what_it_is_behind() {
        assert_eq!(
            super::published_behind(0),
            "published behind a configuration change"
        );
        assert_eq!(
            super::published_behind(1),
            "published behind 1 changed file"
        );
        assert_eq!(
            super::published_behind(3),
            "published behind 3 changed files"
        );
    }

    /// Whether a stale answer names a tree that kept moving: either the read spent its
    /// attempt budget, or a slower rebuild published behind the next move first.
    fn moving_tree_detail(detail: &str) -> bool {
        detail.contains("bounded reconciliation attempts")
            || detail.contains(super::PUBLISHED_BEHIND)
    }

    /// A tree that moves on every attempt spends the read's whole attempt budget, and the
    /// read answers from the publication with a `stale_index` warning naming what the last
    /// capture found ahead, inside the detail's advertised bound.
    #[tokio::test]
    async fn a_read_whose_tree_keeps_moving_answers_stale() -> TestResult {
        let (directory, server) = fixture().await?;
        capture_a_tree_that_keeps_moving(&server, directory.path());

        let answer = tokio::time::timeout(RECONCILED_READ_MAX, search_symbols(&server, "beacon"))
            .await
            .map_err(|_| "a read whose tree keeps moving must answer within the bound")??;

        let (index, captured, detail) = stale_index_of(&answer.warnings)?;
        assert_ne!(
            captured, index,
            "the captured tree is ahead of the snapshot"
        );
        assert!(
            detail.contains("bounded reconciliation attempts"),
            "{detail}"
        );
        assert!(detail.contains("lib.rs moved"), "{detail}");
        assert!(
            detail.contains("the rebuild those changes asked for publishes next"),
            "{detail}"
        );
        assert!(detail.len() <= super::WARNING_DETAIL_BYTES_MAX, "{detail}");
        Ok(())
    }

    /// The same condition on a syntax element listing: the listing answers from the publication and
    /// carries the same warning.
    #[tokio::test]
    async fn a_facets_read_whose_tree_keeps_moving_answers_stale() -> TestResult {
        let (directory, server, id) = canonical_fixture().await?;
        capture_a_tree_that_keeps_moving(&server, directory.path());
        let params = serde_json::from_value(json!({"fqdn": id}))?;

        let answer = tokio::time::timeout(RECONCILED_READ_MAX, server.read_symbol_facets(params))
            .await
            .map_err(|_| "a facets listing whose tree keeps moving must answer within the bound")??
            .0;

        let (_index, _captured, detail) = stale_index_of(&answer.warnings)?;
        assert!(moving_tree_detail(detail), "{detail}");
        Ok(())
    }

    /// The same condition on `search`: once the reconciliation bound is spent, the answer
    /// carries the publication's own rows and the warning, and no refusal.
    #[tokio::test]
    async fn a_search_whose_tree_keeps_moving_answers_stale() -> TestResult {
        let (directory, server) = fixture().await?;
        capture_a_tree_that_keeps_moving(&server, directory.path());

        let answer = tokio::time::timeout(RECONCILED_READ_MAX, run_search(&server, "beacon"))
            .await
            .map_err(|_| "a search whose tree keeps moving must answer within the bound")??;

        let (_index, _captured, detail) = stale_index_of(&answer.warnings)?;
        assert!(moving_tree_detail(detail), "{detail}");
        Ok(())
    }

    /// An epoch that moves while every digest stays equal is an observation that changed
    /// no byte: the capture finds no file moved, so the read answers
    /// from it with nothing to warn about.
    #[tokio::test]
    async fn a_read_whose_epoch_moves_with_every_digest_equal_answers() -> TestResult {
        let (_directory, server) = fixture().await?;
        let validation = Arc::clone(&server.validation);
        let unit = CoreProjectPath::new("lib.rs")?;
        server.force_capture(move |current| {
            // What a write that lands the bytes a file already held leaves behind.
            validation.observe_paths([unit.clone()])?;
            Ok((
                rift_index::TreeCapture::default(),
                current.configuration.fingerprint,
            ))
        });

        let answer = tokio::time::timeout(RECONCILED_READ_MAX, search_symbols(&server, "beacon"))
            .await
            .map_err(|_| "an observation that changed no byte must not make a read wait")??;

        assert_eq!(
            answer.results.len(),
            1,
            "the publication answers: {answer:?}"
        );
        assert!(
            stale_index_of(&answer.warnings).is_err(),
            "a publication that answers for the tree warns about nothing: {:?}",
            answer.warnings
        );
        Ok(())
    }

    /// A capture that fails says nothing about the tree, so the read refuses with the
    /// capture's own failure rather than answering from a publication nothing checked.
    #[tokio::test]
    async fn a_read_whose_capture_fails_refuses() -> TestResult {
        let (_directory, server) = fixture().await?;
        server.force_capture(|_current| {
            errors::server::read_unavailable()
                .operation("test capture")
                .detail("injected capture failure")
                .fail()
        });

        let refusal = tokio::time::timeout(RECONCILED_READ_MAX, search_symbols(&server, "beacon"))
            .await
            .map_err(|_| "a failed capture must refuse within the bound")?
            .expect_err("a failed capture must refuse");

        assert!(
            refusal.message.contains("injected capture failure"),
            "{refusal:?}"
        );
        Ok(())
    }

    /// Captures a candidate successfully, then edits its source before publication. The
    /// candidate publishes behind the observation, under its own epoch, with the edit
    /// left pending and the stale signal raised at the observed epoch. Answers the
    /// publication.
    async fn publish_behind(
        assembled: &UnsupervisedServer,
        next_source: String,
    ) -> TestResult<Arc<PublishedWorkspace>> {
        let server = &assembled.server;
        let validation = Arc::clone(&server.validation);
        let path = CoreProjectPath::new("lib.rs")?;
        let request = server.validation.take_pending();
        let epoch = request.epoch;
        let outcome = rebuild_workspace(
            &assembled.context,
            request,
            move |root: &std::path::Path, limits, request: &RebuildRequest| {
                let candidate = build_workspace_candidate(root, limits, request)?;
                assert!(matches!(candidate, WorkspaceCandidate::Stable { .. }));
                fs::write(root.join("lib.rs"), &next_source)
                    .expect("the later source edit must land");
                validation.observe_paths([path.clone()])?;
                Ok(candidate)
            },
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let (published, _) = server.published.read().await.snapshot();
        assert_eq!(
            published.epoch, epoch,
            "the capture publishes its own epoch"
        );
        assert_eq!(
            server.validation.superseded_after(epoch),
            Some(epoch + 1),
            "the publication behind the edit raises the stale signal"
        );
        let pending = server.validation.take_pending();
        assert_eq!(
            pending
                .work
                .paths()
                .map(CoreProjectPath::as_str)
                .collect::<Vec<_>>(),
            ["lib.rs"],
            "the edit stays pending"
        );
        server.validation.restore_pending(pending.work);
        Ok(published)
    }

    /// Publications behind the tree before a read began say nothing about the tree that read
    /// captures, so the read waits for the rebuild it asked for and answers current.
    #[tokio::test]
    async fn a_read_after_behind_publications_waits_for_its_own_rebuild() -> TestResult {
        use std::future::{Future as _, poll_fn};
        use std::task::Poll;

        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let path = CoreProjectPath::new("lib.rs")?;
        fs::write(directory.path().join("lib.rs"), "pub fn lantern0() {}\n")?;
        server.validation.observe_paths([path.clone()])?;
        for round in 1..=super::INDEX_CAPTURE_ATTEMPTS_MAX {
            publish_behind(&assembled, format!("pub fn lantern{round}() {{}}\n")).await?;
        }
        let superseded = server
            .validation
            .superseded_after(server.published.read().await.current.epoch)
            .ok_or("every round raised its stale signal")?;
        let root = directory.path().to_path_buf();
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rounds = Arc::clone(&captures);
        server.force_capture(move |current| {
            rounds.fetch_add(1, Ordering::Relaxed);
            captured_tree(&root, current)
        });

        let latest = format!("lantern{}", super::INDEX_CAPTURE_ATTEMPTS_MAX);
        let mut waiting = Box::pin(search_symbols(server, &latest));
        poll_fn(|context| {
            assert!(
                waiting.as_mut().poll(context).is_pending(),
                "a publication left behind epoch {superseded}, before the read began, must \
                 not answer the read"
            );
            Poll::Ready(())
        })
        .await;
        assert_eq!(captures.load(Ordering::Relaxed), 1);

        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            workspace_capture(),
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let fresh = tokio::time::timeout(UNWAITED_READ_MAX, waiting)
            .await
            .map_err(|_| "the publication must wake the read")??;
        assert_eq!(
            fresh.results.len(),
            1,
            "the latest source answers: {fresh:?}"
        );
        assert!(
            stale_index_of(&fresh.warnings).is_err(),
            "the read answers from the publication of what it captured: {:?}",
            fresh.warnings
        );
        Ok(())
    }

    /// A rebuild superseded by an observation of what the read already captured, such as
    /// the watcher's late report of a `.gitignore` write, proves no movement. The read's
    /// next capture matches its previous one, so it asks for nothing again and answers
    /// from the publication that follows.
    #[tokio::test]
    async fn a_rebuild_superseded_by_a_late_report_leaves_the_read_waiting() -> TestResult {
        use std::future::{Future as _, poll_fn};
        use std::task::Poll;

        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        fs::write(directory.path().join("lib.rs"), "pub fn lantern() {}\n")?;
        let root = directory.path().to_path_buf();
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rounds = Arc::clone(&captures);
        server.force_capture(move |current| {
            rounds.fetch_add(1, Ordering::Relaxed);
            captured_tree(&root, current)
        });

        let mut waiting = Box::pin(search_symbols(server, "lantern"));
        poll_fn(|context| {
            assert!(waiting.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(captures.load(Ordering::Relaxed), 1);
        assert_eq!(server.validation.observed_epoch(), 1, "the read asked once");

        let validation = Arc::clone(&server.validation);
        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            move |root: &std::path::Path, limits, request: &RebuildRequest| {
                let candidate = build_workspace_candidate(root, limits, request)?;
                validation.observe_whole_workspace()?;
                Ok(candidate)
            },
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Superseded);

        poll_fn(|context| {
            assert!(
                waiting.as_mut().poll(context).is_pending(),
                "a supersession that moved nothing must not answer the read"
            );
            Poll::Ready(())
        })
        .await;
        assert_eq!(
            captures.load(Ordering::Relaxed),
            2,
            "the supersession woke the read"
        );
        assert_eq!(
            server.validation.observed_epoch(),
            2,
            "a capture that matches the read's previous one asks for nothing again"
        );

        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            workspace_capture(),
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let fresh = tokio::time::timeout(UNWAITED_READ_MAX, waiting)
            .await
            .map_err(|_| "the publication must wake the read")??;
        assert_eq!(
            fresh.results.len(),
            1,
            "the edited source answers: {fresh:?}"
        );
        assert!(
            stale_index_of(&fresh.warnings).is_err(),
            "the read answers from a current publication: {:?}",
            fresh.warnings
        );
        Ok(())
    }

    /// A publication behind the tree wakes an existing read, which answers stale from it.
    /// The exception ends when the next publication lands, so a later ordinary edit still
    /// waits for fresh content.
    #[tokio::test]
    async fn a_behind_publication_wakes_a_read_and_a_current_one_restores_its_wait() -> TestResult {
        use std::future::{Future as _, poll_fn};
        use std::task::Poll;

        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let path = CoreProjectPath::new("lib.rs")?;
        fs::write(directory.path().join("lib.rs"), "pub fn lantern0() {}\n")?;
        server.validation.observe_paths([path.clone()])?;
        let root = directory.path().to_path_buf();
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rounds = Arc::clone(&captures);
        server.force_capture(move |current| {
            rounds.fetch_add(1, Ordering::Relaxed);
            captured_tree(&root, current)
        });

        let mut waiting = Box::pin(search_symbols(server, "lantern0"));
        poll_fn(|context| {
            assert!(waiting.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(
            captures.load(Ordering::Relaxed),
            1,
            "the read reached its publication wait"
        );
        let published = publish_behind(&assembled, "pub fn lantern1() {}\n".to_owned()).await?;
        let stale = tokio::time::timeout(UNWAITED_READ_MAX, waiting)
            .await
            .map_err(|_| "a publication behind the tree must wake the waiting read")??;
        assert_eq!(stale.results.len(), 1);
        assert_eq!(
            captures.load(Ordering::Relaxed),
            2,
            "the woken read captured the tree that moved during it"
        );
        let (index, captured_revision, detail) = stale_index_of(&stale.warnings)?;
        assert_eq!(index, published.reads.tree_revision());
        assert_ne!(index, captured_revision);
        assert!(detail.contains("lib.rs moved"), "{detail}");
        assert!(detail.contains(super::PUBLISHED_BEHIND), "{detail}");
        assert!(
            !detail.contains("bounded reconciliation attempts"),
            "{detail}"
        );

        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            workspace_capture(),
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let published_epoch = server.published.read().await.current.epoch;
        assert!(
            server
                .validation
                .superseded_after(published_epoch)
                .is_none()
        );

        fs::write(directory.path().join("lib.rs"), "pub fn lantern2() {}\n")?;
        server.validation.observe_paths([path])?;
        captures.store(0, Ordering::Relaxed);
        let mut waiting = Box::pin(search_symbols(server, "lantern2"));
        poll_fn(|context| {
            assert!(waiting.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(
            captures.load(Ordering::Relaxed),
            1,
            "the later edit still waits for publication"
        );
        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            workspace_capture(),
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let fresh = tokio::time::timeout(UNWAITED_READ_MAX, waiting)
            .await
            .map_err(|_| "the later publication must wake the read")??;
        assert_eq!(fresh.results.len(), 1, "the new declaration must answer");
        assert!(
            stale_index_of(&fresh.warnings).is_err(),
            "the published edit answers fresh"
        );
        Ok(())
    }

    /// A capture stopped while it runs by an observation of what the read already
    /// captured proves no movement, exactly as one superseded at publication does: the
    /// read captures again, finds its previous tree, and keeps waiting for its rebuild.
    #[tokio::test]
    async fn a_capture_stopped_by_a_late_report_leaves_the_read_waiting() -> TestResult {
        use std::future::{Future as _, poll_fn};
        use std::task::Poll;

        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        fs::write(directory.path().join("lib.rs"), "pub fn lantern() {}\n")?;
        let root = directory.path().to_path_buf();
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rounds = Arc::clone(&captures);
        server.force_capture(move |current| {
            rounds.fetch_add(1, Ordering::Relaxed);
            captured_tree(&root, current)
        });

        let mut waiting = Box::pin(search_symbols(server, "lantern"));
        poll_fn(|context| {
            assert!(waiting.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(captures.load(Ordering::Relaxed), 1);

        let validation = Arc::clone(&server.validation);
        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            move |root: &std::path::Path, limits, request: &RebuildRequest| {
                validation.observe_whole_workspace()?;
                let candidate = build_workspace_candidate(root, limits, request)?;
                assert!(
                    matches!(candidate, WorkspaceCandidate::Superseded),
                    "the capture stops before it builds a candidate"
                );
                Ok(candidate)
            },
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Superseded);

        poll_fn(|context| {
            assert!(
                waiting.as_mut().poll(context).is_pending(),
                "a stopped capture that moved nothing must not answer the read"
            );
            Poll::Ready(())
        })
        .await;
        assert_eq!(
            captures.load(Ordering::Relaxed),
            2,
            "the stopped capture woke the read"
        );
        assert_eq!(
            server.validation.observed_epoch(),
            2,
            "a capture that matches the read's previous one asks for nothing again"
        );

        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            workspace_capture(),
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let fresh = tokio::time::timeout(UNWAITED_READ_MAX, waiting)
            .await
            .map_err(|_| "the publication must wake the read")??;
        assert_eq!(
            fresh.results.len(),
            1,
            "the edited source answers: {fresh:?}"
        );
        assert!(
            stale_index_of(&fresh.warnings).is_err(),
            "the read answers from a current publication: {:?}",
            fresh.warnings
        );
        Ok(())
    }

    /// A capture that meets another moved file while it runs still publishes what it
    /// read, and wakes a waiting read. The tree that read captures next differs from its
    /// previous capture, so it answers from that publication with `stale_index`.
    #[tokio::test]
    async fn a_capture_that_met_moved_bytes_publishes_and_wakes_a_read_that_answers_stale()
    -> TestResult {
        use std::future::{Future as _, poll_fn};
        use std::task::Poll;

        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        fs::write(directory.path().join("lib.rs"), "pub fn lantern0() {}\n")?;
        server
            .validation
            .observe_paths([CoreProjectPath::new("lib.rs")?])?;
        let root = directory.path().to_path_buf();
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rounds = Arc::clone(&captures);
        server.force_capture(move |current| {
            rounds.fetch_add(1, Ordering::Relaxed);
            captured_tree(&root, current)
        });

        let mut waiting = Box::pin(search_symbols(server, "lantern0"));
        poll_fn(|context| {
            assert!(waiting.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(captures.load(Ordering::Relaxed), 1);
        let validation = Arc::clone(&server.validation);
        let request = server.validation.take_pending();
        let epoch = request.epoch;
        let outcome = rebuild_workspace(
            &assembled.context,
            request,
            move |root: &std::path::Path, limits, request: &RebuildRequest| {
                fs::write(root.join("other.rs"), "pub fn other() {}\n")
                    .expect("the later source must land");
                let path = CoreProjectPath::new("other.rs").expect("fixture path is valid");
                validation.observe_paths([path])?;
                let candidate = build_workspace_candidate(root, limits, request)?;
                assert!(
                    matches!(candidate, WorkspaceCandidate::Stable { .. }),
                    "the capture runs to its end"
                );
                Ok(candidate)
            },
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let (published, _) = server.published.read().await.snapshot();
        assert_eq!(
            published.epoch, epoch,
            "the capture publishes its own epoch"
        );

        let stale = tokio::time::timeout(UNWAITED_READ_MAX, waiting)
            .await
            .map_err(|_| "a publication behind the tree must wake the waiting read")??;
        assert_eq!(stale.results.len(), 1);
        assert_eq!(
            captures.load(Ordering::Relaxed),
            2,
            "the woken read captured the tree that moved during it"
        );
        let (index, captured_revision, detail) = stale_index_of(&stale.warnings)?;
        assert_eq!(index, published.reads.tree_revision());
        assert_ne!(index, captured_revision);
        assert!(detail.contains("other.rs"), "{detail}");
        assert!(detail.contains(super::PUBLISHED_BEHIND), "{detail}");
        Ok(())
    }

    /// A stalled source rebuild answers from the last publication, marked stale, without
    /// requiring supersession.
    #[tokio::test]
    async fn a_read_of_a_pending_edit_answers_stale_without_a_superseded_capture() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "[server]\nreadiness_timeout = \"1s\"\n")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        fs::write(directory.path().join("lib.rs"), "pub fn lantern() {}\n")?;
        let epoch = observe_without_recording_a_failure(server, "lib.rs", 3)?;
        assert_eq!(epoch, 3);
        assert_eq!(server.published.read().await.current.epoch, 0);
        let answer = tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(server, "beacon"))
            .await
            .map_err(|_| "a pending edit must resolve inside the readiness bound")??;
        assert_eq!(
            answer.results.len(),
            1,
            "the last publication still holds beacon: {answer:?}"
        );
        assert!(
            format!("{:?}", answer.results[0]).contains("\"beacon\""),
            "the stale answer holds the published beacon: {answer:?}"
        );
        assert!(
            answer
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::StaleIndex { .. })),
            "an answer from a publication behind the tree says it is stale: {answer:?}"
        );
        assert_eq!(server.published.read().await.current.epoch, 0);
        Ok(())
    }

    /// A captured configuration change still needs acceptance before a read can use its
    /// policy. Without a publisher, the existing readiness deadline refuses the read.
    #[tokio::test]
    async fn a_read_waits_for_configuration_acceptance_before_answering() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "[server]\nreadiness_timeout = \"1s\"\n")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        fs::write(directory.path().join("lib.rs"), "pub fn lantern0() {}\n")?;
        server
            .validation
            .observe_paths([CoreProjectPath::new("lib.rs")?])?;
        publish_behind(&assembled, "pub fn lantern1() {}\n".to_owned()).await?;
        super::hermetic_workspace(directory.path(), "[server]\nreadiness_timeout = \"0ms\"\n")?;

        let error = tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(server, "beacon"))
            .await
            .map_err(|_| "configuration acceptance must stay inside the readiness bound")?
            .expect_err("an unpublished configuration must not answer from the old policy");

        assert!(
            error.message.contains("filesystem events behind the tree"),
            "{error:?}"
        );
        let wire = error.data.ok_or("typed refusal")?;
        assert_eq!(wire["code"], json!("temporarily_unavailable"));
        assert_eq!(wire["phase"], json!("read"));
        Ok(())
    }

    /// Configuration movement on the last capture must not use the exhausted read's
    /// stale fallback under the previous policy.
    #[tokio::test]
    async fn a_read_refuses_configuration_movement_on_its_last_capture() -> TestResult {
        let (directory, server) = fixture().await?;
        let root = directory.path().to_path_buf();
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rounds = Arc::clone(&captures);
        server.force_capture(move |current| {
            let round = rounds.fetch_add(1, Ordering::Relaxed) + 1;
            fs::write(
                root.join("lib.rs"),
                format!("pub fn lantern{round}() {{}}\n"),
            )
            .expect("the source edit must land");
            if round == super::INDEX_CAPTURE_ATTEMPTS_MAX {
                super::hermetic_workspace(&root, "[server]\nreadiness_timeout = \"0ms\"\n")
                    .expect("the configuration edit must land");
            }
            captured_tree(&root, current)
        });

        let error = tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(&server, "beacon"))
            .await
            .map_err(|_| "the last capture must refuse within the read bound")?
            .expect_err("configuration movement must not answer from the old policy");

        assert_eq!(
            captures.load(Ordering::Relaxed),
            super::INDEX_CAPTURE_ATTEMPTS_MAX
        );
        assert!(
            error.message.contains("bounded reconciliation attempts"),
            "{error:?}"
        );
        assert_eq!(error.data.ok_or("typed refusal")?["phase"], json!("read"));
        Ok(())
    }

    /// Observes `path` `events` times and records no rebuild failure, so the observed
    /// epoch runs ahead of the published one with nothing to resolve it.
    fn observe_without_recording_a_failure(
        server: &RiftMcp,
        path: &str,
        events: u64,
    ) -> TestResult<u64> {
        let mut epoch = 0;
        for _event in 0..events {
            epoch = server
                .validation
                .observe_paths([CoreProjectPath::new(path)?])
                .map_err(|error| format!("observation must land: {error:?}"))?;
        }
        Ok(epoch)
    }

    #[test]
    fn a_stale_index_detail_is_cut_at_its_advertised_bound() {
        let long = "x".repeat(super::WARNING_DETAIL_BYTES_MAX + 1);
        assert_eq!(
            super::bounded_detail(long, super::WARNING_DETAIL_BYTES_MAX).len(),
            super::WARNING_DETAIL_BYTES_MAX
        );
        let exact = "y".repeat(super::WARNING_DETAIL_BYTES_MAX);
        assert_eq!(
            super::bounded_detail(exact.clone(), super::WARNING_DETAIL_BYTES_MAX),
            exact
        );
        let multibyte = "\u{e9}".repeat(3);
        assert_eq!(super::bounded_detail(multibyte, 3), "\u{e9}");
    }

    /// A deadline budget for tests that do not involve a held lexical commit.
    const REQUEST_DEADLINE_TEST_BUDGET: Duration = Duration::from_millis(100);

    /// A server over a one-declaration workspace whose lexical lane runs over a
    /// [`StoreDouble`] holding every write at its gate, with the double the test releases
    /// them through. Returns once the first write is held.
    async fn server_over_gated_store(
        root: &std::path::Path,
        configuration: &str,
    ) -> TestResult<(RiftMcp, Arc<StoreDouble>)> {
        tokio::time::resume();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(root, configuration)?;
        let double = StoreDouble::new();
        let gate = Arc::clone(&double);
        let assembled = RiftMcp::assemble_settled(
            super::absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            super::workspace_watcher,
            move |index, blocking, cancellation, analyzer_revision| {
                gate.attach(index);
                LexicalLane::spawn_over(
                    gate,
                    crate::validation::lexical_double::UNBOUNDED,
                    blocking,
                    cancellation,
                    analyzer_revision,
                )
            },
            None,
        )
        .await?;
        let server = assembled.supervised().await;
        // The first write is a whole one, and a store holding nothing it can keep is cleared
        // before a whole write lands, so the write is held once the apply follows the clear.
        let revision = current_publication(&server)
            .await
            .reads
            .tree_revision()
            .to_owned();
        assert_eq!(
            double.calls_within_bound(2).await?,
            vec![("clear", String::new()), ("apply", revision)]
        );
        Ok((server, double))
    }

    /// A server whose workspace database pools one connection, waiting at most the least
    /// `[search] busy_timeout` for it, with its lexical lane held at the gate so no write
    /// takes that connection; returns the database to hold the connection through.
    async fn server_over_one_slot(
        root: &std::path::Path,
    ) -> TestResult<(
        RiftMcp,
        Arc<StoreDouble>,
        Arc<rift_index::WorkspaceDatabase>,
    )> {
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(
            root,
            "\n[search]\npool_slots = 1\nbusy_timeout = \"100ms\"\n",
        )?;
        let storage = WorkspaceStorage::open(root).await?;
        let database = storage.database();
        let double = StoreDouble::new();
        let gate = Arc::clone(&double);
        let assembled = RiftMcp::assemble_settled(
            super::absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            Some(storage),
            crate::identity::BuildCheckout::Unversioned,
            super::workspace_watcher,
            move |index, blocking, cancellation, analyzer_revision| {
                gate.attach(index);
                LexicalLane::spawn_over(
                    gate,
                    crate::validation::lexical_double::UNBOUNDED,
                    blocking,
                    cancellation,
                    analyzer_revision,
                )
            },
            None,
        )
        .await?;
        let server = assembled.supervised().await;
        // The first write is a whole one, and a store holding nothing it can keep is cleared
        // before a whole write lands. The double runs the clear through the store at once,
        // on the one pooled connection; the apply that follows waits at the gate before it
        // checks a connection out. So the slot is free once the apply follows the clear.
        let revision = current_publication(&server)
            .await
            .reads
            .tree_revision()
            .to_owned();
        assert_eq!(
            double.calls_within_bound(2).await?,
            vec![("clear", String::new()), ("apply", revision)]
        );
        Ok((server, double, database))
    }

    /// A search whose store read meets a pool with no free connection answers from its
    /// other rankers, warning that the full-text ranking was unavailable and naming the
    /// slot wait, instead of refusing the whole request.
    #[tokio::test]
    async fn a_search_that_gets_no_pooled_connection_ranks_without_the_store() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, _double, database) = server_over_one_slot(directory.path()).await?;
        let held = database.hold_connection().await?;

        let answer = tokio::time::timeout(UNWAITED_READ_MAX, run_search(&server, "beacon"))
            .await
            .map_err(|_elapsed| "the search waited past its bound for the held connection")?
            .map_err(|refusal| format!("the search must answer without the store: {refusal:?}"))?;
        drop(held);

        assert!(
            answer
                .results
                .iter()
                .any(|hit| format!("{hit:?}").contains("beacon")),
            "identifier matching answers while the store is out of reach: {:?}",
            answer.results
        );
        let detail = answer
            .warnings
            .iter()
            .find_map(|warning| match warning {
                ReadWarning::LexicalRankingUnavailable { detail } => Some(detail.clone()),
                _ => None,
            })
            .ok_or("the answer warns that the full-text ranking was unavailable")?;
        assert!(detail.contains("pool_slots"), "{detail}");
        assert!(detail.contains("busy_timeout"), "{detail}");
        Ok(())
    }

    /// A `pattern` search whose trigram read meets a pool with no free connection answers
    /// from every held file instead of refusing the request.
    #[tokio::test]
    async fn a_pattern_search_with_no_pooled_connection_verifies_every_held_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, _double, database) = server_over_one_slot(directory.path()).await?;
        let params: SearchParams =
            serde_json::from_value(json!({"pattern": r"fn bea\w+\(", "target": "file"}))?;
        let held = database.hold_connection().await?;

        let answer = tokio::time::timeout(
            UNWAITED_READ_MAX,
            server.answered_search(Parameters(params)),
        )
        .await
        .map_err(|_elapsed| "the pattern search waited past its bound for the held connection")?
        .map_err(|refusal| {
            format!("the pattern search must answer without the store: {refusal:?}")
        })?
        .0;
        drop(held);

        assert_eq!(
            pattern_hits(&answer),
            vec![(Some("lib.rs".to_owned()), Some((4, 14)))],
            "every held file is verified while the store is out of reach"
        );
        assert!(
            answer.warnings.is_empty(),
            "a complete answer warns nothing: {:?}",
            answer.warnings
        );
        Ok(())
    }

    /// A `pattern` holding no trigram leaves the store unread and verifies every held file.
    #[tokio::test]
    async fn a_pattern_holding_no_trigram_verifies_every_held_file() -> TestResult {
        let (_directory, server) = fixture().await?;

        let params: SearchParams =
            serde_json::from_value(json!({"pattern": "fn", "target": "file"}))?;
        let answer = server.answered_search(Parameters(params)).await?.0;
        assert_eq!(
            pattern_hits(&answer),
            vec![(Some("lib.rs".to_owned()), Some((4, 6)))]
        );
        assert!(answer.warnings.is_empty());
        Ok(())
    }

    /// A query of punctuation alone carries no term: once the store holds the served tree,
    /// the store ranks it, reads no term's document frequency, and answers nothing.
    #[tokio::test(start_paused = true)]
    async fn a_query_of_punctuation_alone_answers_nothing_from_the_store() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = server_over_gated_store(directory.path(), "").await?;
        double.release_one();
        search_after_population(&server, "beacon").await?;
        let answer = run_search(&server, "--- ...").await?;
        assert!(answer.results.is_empty());
        assert!(store_ranked(&answer));
        Ok(())
    }

    /// A sync served beside a watcher that published a newer tree after the sync read its
    /// snapshot hands its write for the newer tree, the one current when it hands, never
    /// for the snapshot it read first; so the store is not set back to a stale tree.
    #[tokio::test(start_paused = true)]
    async fn a_served_sync_hands_its_write_for_the_tree_current_at_the_hand() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let (server, double) = server_over_gated_store(root, "").await?;
        let stale = current_publication(&server).await;
        double.release_one();
        fs::write(
            root.join("lib.rs"),
            "pub fn beacon() {}\npub fn lantern() {}\n",
        )?;
        let mut newer = current_publication(&server).await;
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            if newer.reads.tree_revision() != stale.reads.tree_revision()
                && newer.preparation.is_none()
            {
                break;
            }
            tokio::time::sleep(SEARCH_TIER_POLL).await;
            newer = current_publication(&server).await;
        }
        assert_ne!(
            newer.reads.tree_revision(),
            stale.reads.tree_revision(),
            "the watcher publishes the edited tree"
        );
        let lane = server.lexical.clone();

        let handed = super::maintenance::hand_current(
            &server.published,
            &lane,
            (crate::validation::LexicalWrite::Refresh, &Arc::default()),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await?;

        assert_eq!(
            handed.reads.tree_revision(),
            current_publication(&server).await.reads.tree_revision()
        );
        assert_ne!(handed.reads.tree_revision(), stale.reads.tree_revision());
        Ok(())
    }

    /// A served sync after startup reports the pages of the publication it hands its write
    /// for, once, never those of the publication the server answered from before an edit
    /// added a page.
    #[tokio::test(start_paused = true)]
    async fn a_served_sync_reports_the_pages_of_the_publication_it_hands() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let (server, double) = server_over_gated_store(root, "").await?;
        let stale = current_publication(&server).await;
        double.release_one();
        let pages_of = |published: &crate::validation::PublishedWorkspace| {
            published
                .reads
                .documentation_snapshot()
                .index()
                .sources
                .len() as u64
        };
        fs::write(root.join("README.md"), "# Example\n\nCalls `beacon`.\n")?;
        let mut newer = current_publication(&server).await;
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            if pages_of(&newer) != pages_of(&stale) && newer.preparation.is_none() {
                break;
            }
            tokio::time::sleep(SEARCH_TIER_POLL).await;
            newer = current_publication(&server).await;
        }
        assert_eq!(
            pages_of(&newer),
            pages_of(&stale) + 1,
            "the edit adds a page"
        );

        let handed = super::maintenance::hand_current(
            &server.published,
            &server.lexical,
            (crate::validation::LexicalWrite::Refresh, &Arc::default()),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await?;
        let steps = std::sync::Mutex::new(Vec::new());
        let record = |step| steps.lock().expect("steps").push(step);
        let report = super::maintenance::PagesReport::default();
        report.report(&handed, &record);
        report.report(&stale, &record);

        assert_eq!(
            *steps.lock().expect("steps"),
            [
                crate::index_management::IndexProgress::DocumentationWritten {
                    pages: pages_of(&newer)
                }
            ]
        );
        assert_eq!(report.pages(), Some(pages_of(&newer)));
        Ok(())
    }

    /// A served sync whose lexical lane ended with the server answers that the server
    /// stopped, instead of reporting a write the lane dropped.
    #[tokio::test(start_paused = true)]
    async fn a_served_sync_after_the_lane_ended_answers_that_the_server_stopped() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = server_over_gated_store(directory.path(), "").await?;
        double.release_one();
        let lane = server.lexical.clone();
        server.validation.cancellation.cancel();
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            if lane.has_ended() {
                break;
            }
            tokio::time::sleep(SEARCH_TIER_POLL).await;
        }
        assert!(lane.has_ended(), "a cancelled server ends its lexical lane");

        let refused = super::maintenance::hand_current(
            &server.published,
            &lane,
            (crate::validation::LexicalWrite::Refresh, &Arc::default()),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .err()
        .ok_or("a write the ended lane dropped is refused")?;

        assert!(
            refused.to_string().contains("the server stopped"),
            "{refused}"
        );
        Ok(())
    }

    /// The publication `server` currently answers from.
    async fn current_publication(server: &RiftMcp) -> Arc<PublishedWorkspace> {
        Arc::clone(&server.published.read().await.current)
    }

    /// A `pattern` request answers from every held file while the store has not committed
    /// the captured tree, with nothing about the store to warn, then reads the trigram
    /// index once the commit lands; both answers carry the same verified hit.
    #[tokio::test(start_paused = true)]
    async fn a_pattern_search_reads_the_trigram_candidates_of_the_captured_tree() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = server_over_gated_store(directory.path(), "").await?;
        let params: SearchParams =
            serde_json::from_value(json!({"pattern": r"fn bea\w+\(", "target": "file"}))?;
        let located = |answer: &SearchResult| {
            answer
                .results
                .iter()
                .map(|hit| {
                    (
                        hit.path.as_ref().map(|path| path.0.clone()),
                        hit.line,
                        hit.range.as_ref().map(|range| (range.start, range.end)),
                    )
                })
                .collect::<Vec<_>>()
        };
        let expected = [(Some("lib.rs".to_owned()), Some(1), Some((4, 14)))];

        let before = server.answered_search(Parameters(params.clone())).await?.0;
        assert_eq!(located(&before), expected);
        assert!(before.warnings.is_empty(), "{:?}", before.warnings);

        double.release_one();
        search_after_population(&server, "beacon").await?;
        let candidates = trigram_candidates_after_population(&server, &params).await?;
        assert_eq!(
            candidates.candidates().len(),
            1,
            "lib.rs alone holds `fn bea`"
        );
        let after = server.answered_search(Parameters(params)).await?.0;
        assert_eq!(located(&after), expected);
        Ok(())
    }

    /// Polls `params`' trigram selection until the lexical lane's trigram batches have
    /// indexed every row the store holds.
    async fn trigram_candidates_after_population(
        server: &RiftMcp,
        params: &SearchParams,
    ) -> TestResult<rift_index::PatternCandidates> {
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            let published = current_publication(server).await;
            let ranking = server
                .ranking(params, &published)
                .await?
                .ok_or("a pattern always ranks")?;
            let candidates = ranking
                .answer
                .pattern_candidates()
                .ok_or("the store answered the prefilter")?;
            if candidates.unindexed().is_none() {
                return Ok(candidates.clone());
            }
            tokio::time::sleep(SEARCH_TIER_POLL).await;
        }
        Err("the lexical lane never caught the trigram index up".into())
    }

    /// Notes past a candidate bound of 100 rows, each a text file of one row.
    const TRIGRAM_FIXTURE_NOTES: usize = 150;

    /// A server over `lib.rs` and [`TRIGRAM_FIXTURE_NOTES`] text notes whose lexical lane
    /// runs over a [`StoreDouble`] holding every trigram batch after the first write, with
    /// `configuration` in `rift.toml`. Returns once that write has landed.
    async fn server_with_trigrams_held(
        root: &std::path::Path,
        configuration: &str,
    ) -> TestResult<(RiftMcp, Arc<StoreDouble>)> {
        tokio::time::resume();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        for note in 0..TRIGRAM_FIXTURE_NOTES {
            let note_path = root.join(format!("note_{note:03}.txt"));
            fs::write(note_path, format!("harbor note {note}\n"))?;
        }
        super::hermetic_workspace(root, configuration)?;
        let double = StoreDouble::new();
        double.hold_trigrams_after_writes(1);
        let gate = Arc::clone(&double);
        let assembled = RiftMcp::assemble_settled(
            super::absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            super::workspace_watcher,
            move |index, blocking, cancellation, analyzer_revision| {
                gate.attach(index);
                LexicalLane::spawn_over(
                    gate,
                    crate::validation::lexical_double::UNBOUNDED,
                    blocking,
                    cancellation,
                    analyzer_revision,
                )
            },
            None,
        )
        .await?;
        let server = assembled.supervised().await;
        double.release_one();
        search_after_population(&server, "beacon").await?;
        Ok((server, double))
    }

    /// One hit of a pattern answer as its path and byte range.
    type PatternHit = (Option<String>, Option<(u64, u64)>);

    /// Each hit of a pattern answer as its path and byte range.
    fn pattern_hits(answer: &SearchResult) -> Vec<PatternHit> {
        answer
            .results
            .iter()
            .map(|hit| {
                (
                    hit.path.as_ref().map(|path| path.0.clone()),
                    hit.range.as_ref().map(|range| (range.start, range.end)),
                )
            })
            .collect()
    }

    /// The answer a scan of every file `server`'s publication holds gives `params`.
    async fn scanned(server: &RiftMcp, params: &SearchParams) -> TestResult<SearchResult> {
        let published = current_publication(server).await;
        Ok(published
            .reads
            .search(params, &StoreAnswer::identifier_only())?)
    }

    /// Rows the trigram index lacks are verified beside the ones it selects while they fit
    /// the `[search]` bounds, so a search right after a write, with every trigram batch
    /// held, answers at once and in full, warning nothing.
    #[tokio::test(start_paused = true)]
    async fn a_pattern_search_verifies_the_rows_the_trigram_index_lacks_while_they_fit()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, _double) = Box::pin(server_with_trigrams_held(directory.path(), "")).await?;
        let params: SearchParams =
            serde_json::from_value(json!({"pattern": r"harbor note 1\d\b", "target": "file"}))?;
        let answer = tokio::time::timeout(
            UNWAITED_READ_MAX,
            server.answered_search(Parameters(params.clone())),
        )
        .await
        .map_err(|_| "a pattern search never waits for the trigram index")??
        .0;
        assert!(answer.warnings.is_empty(), "{:?}", answer.warnings);
        assert_eq!(pattern_hits(&answer).len(), 10, "notes 10 to 19");
        assert_eq!(
            pattern_hits(&answer),
            pattern_hits(&scanned(&server, &params).await?)
        );

        let published = current_publication(&server).await;
        let ranking = server
            .ranking(&params, &published)
            .await?
            .ok_or("a pattern always ranks")?;
        let unindexed = ranking
            .answer
            .pattern_candidates()
            .and_then(rift_index::PatternCandidates::unindexed)
            .ok_or("every batch after the write is held, so rows still lack trigrams")?;
        assert_eq!(unindexed.prepared(), 0);
        assert!(
            unindexed.completed().is_some(),
            "the lacking rows fit the default bounds"
        );
        Ok(())
    }

    /// Past `pattern_candidate_rows`, a search while every trigram batch is held answers at
    /// once from the rows the index holds, and carries `pattern_index_preparing` counting
    /// them; the answer validates against the served `search` output schema. Once the
    /// batches land, the warning goes and the answer equals a scan of every held file.
    #[tokio::test(start_paused = true)]
    async fn a_pattern_search_past_the_bounds_warns_until_the_trigram_index_catches_up()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = Box::pin(server_with_trigrams_held(
            directory.path(),
            "[search]\npattern_candidate_rows = 100\n",
        ))
        .await?;
        let params: SearchParams =
            serde_json::from_value(json!({"pattern": r"harbor note 1\d\b", "target": "file"}))?;
        let held = tokio::time::timeout(
            UNWAITED_READ_MAX,
            server.answered_search(Parameters(params.clone())),
        )
        .await
        .map_err(|_| "a pattern search never waits for the trigram index")??
        .0;
        let preparing: Vec<(u64, u64)> = held
            .warnings
            .iter()
            .filter_map(|warning| match warning {
                ReadWarning::PatternIndexPreparing {
                    prepared, total, ..
                } => Some((*prepared, *total)),
                _ => None,
            })
            .collect();
        let [(prepared, total)] = preparing.as_slice() else {
            return Err(format!("one preparation warning: {:?}", held.warnings).into());
        };
        assert_eq!(*prepared, 0, "the held batches indexed no row");
        assert!(*total > 100, "every note and lib.rs store a row: {total}");
        assert!(
            held.results.is_empty(),
            "the index holds no row to verify: {:?}",
            held.results
        );
        double.release_trigrams();
        let mut settled = server.answered_search(Parameters(params.clone())).await?.0;
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            if settled.warnings.is_empty() {
                break;
            }
            tokio::time::sleep(SEARCH_TIER_POLL).await;
            settled = server.answered_search(Parameters(params.clone())).await?.0;
        }
        assert!(settled.warnings.is_empty(), "{:?}", settled.warnings);
        assert_eq!(pattern_hits(&settled).len(), 10, "notes 10 to 19");
        assert_eq!(
            pattern_hits(&settled),
            pattern_hits(&scanned(&server, &params).await?)
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_search_answers_by_identifier_before_the_lexical_commit_lands() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) =
            server_over_gated_store(directory.path(), "[server]\nreadiness_timeout = \"30s\"\n")
                .await?;
        let revision = current_publication(&server)
            .await
            .reads
            .tree_revision()
            .to_owned();

        let answer = tokio::time::timeout(UNWAITED_READ_MAX, run_search(&server, "beacon"))
            .await
            .map_err(|_| "the identifier answer waits behind the held lexical write")??;
        assert!(
            !answer.results.is_empty(),
            "identifier matching answers while the commit is held"
        );
        let detail = answer
            .warnings
            .iter()
            .find_map(|warning| match warning {
                ReadWarning::LexicalRankingUnavailable { detail } => Some(detail.clone()),
                _ => None,
            })
            .ok_or("the identifier answer names the held lexical commit")?;
        assert!(
            detail.contains(&format!("still committing tree revision {revision}")),
            "{detail}"
        );

        let params = serde_json::from_value(json!({"query": "beacon", "scope": "local"}))?;
        let pending = server.graph_search(params).await?;
        assert!(matches!(
            pending,
            rift_protocol::search_read::SearchReadResult::Unavailable(
                rift_protocol::search_read::SearchUnavailable::Unavailable {
                    reason: rift_protocol::symbol_read::SymbolUnavailableReason::IndexPreparing,
                    ..
                }
            )
        ));

        double.release_one();
        let ranked = search_after_population(&server, "beacon").await?;
        assert!(
            store_ranked(&ranked) && ranked.warnings.is_empty(),
            "a landed commit clears the warning: {:?}",
            ranked.warnings
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn index_status_tracks_pending_lexical_commit() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = server_over_gated_store(directory.path(), "").await?;
        assert!(server.index_status().await.indexing);
        let lane = &server.lexical;
        let landed = lane.landed();
        double.release_one();
        tokio::time::timeout(UNWAITED_READ_MAX, landed).await?;
        assert!(!server.index_status().await.indexing);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_without_a_stamp_keeps_the_commit_it_overlapped() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = server_over_gated_store(directory.path(), "").await?;
        let published = current_publication(&server).await;
        let revision = published.reads.tree_revision();
        let lane = &server.lexical;
        let index = &server.search_index;
        let query = super::ParsedQuery::parse("beacon")?;
        assert_eq!(lane.commit_state(revision), LexicalCommitState::Committing);

        let (searched, commit) = server
            .store_answer(revision, || async {
                let searched = server
                    .read_store(
                        index,
                        revision,
                        &query,
                        (None, super::HistoryRead::Skipped),
                        None,
                    )
                    .await?;
                assert!(matches!(searched, RevisionScoped::NoRevision));
                let landed = lane.landed();
                double.release_one();
                tokio::time::timeout(UNWAITED_READ_MAX, landed)
                    .await
                    .expect("released lexical write must land");
                assert_eq!(lane.commit_state(revision), LexicalCommitState::Settled);
                Ok(searched)
            })
            .await
            .map_err(|error| format!("store read: {error:?}"))?;
        assert!(matches!(searched, RevisionScoped::NoRevision));
        assert_eq!(commit.state, LexicalCommitState::Committing);

        let ranked = run_search(&server, "beacon").await?;
        assert!(store_ranked(&ranked) && ranked.warnings.is_empty());

        let (_, settled) = server
            .store_answer(revision, || {
                std::future::ready(Ok(RevisionScoped::NoRevision))
            })
            .await
            .map_err(|error| format!("store read: {error:?}"))?;
        assert_eq!(settled.state, LexicalCommitState::Settled);
        Ok(())
    }

    /// A settled store ranks the answer without warnings.
    #[tokio::test(start_paused = true)]
    async fn a_search_over_a_settled_store_never_waits() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = server_over_gated_store(directory.path(), "").await?;
        double.release_one();
        search_after_population(&server, "beacon").await?;
        let published = current_publication(&server).await;
        let params: SearchParams = serde_json::from_value(json!({"query": "beacon"}))?;
        let ranking = server
            .ranking(&params, &published)
            .await?
            .ok_or("a settled store ranks")?;
        assert!(
            ranking.warnings.is_empty(),
            "a settled store warns nothing: {:?}",
            ranking.warnings
        );
        Ok(())
    }

    /// One request's budget, spent across its waits rather than once per wait.
    #[tokio::test(start_paused = true)]
    async fn a_request_deadline_spends_one_budget_across_its_waits() -> TestResult {
        let deadline = RequestDeadline::starting(REQUEST_DEADLINE_TEST_BUDGET);

        assert_eq!(deadline.budget(), REQUEST_DEADLINE_TEST_BUDGET);
        assert_eq!(deadline.remaining(), REQUEST_DEADLINE_TEST_BUDGET);
        assert!(
            !deadline.is_spent(),
            "a request that just entered has its budget"
        );

        tokio::time::sleep(REQUEST_DEADLINE_TEST_BUDGET / 4).await;
        assert_eq!(
            deadline.remaining(),
            REQUEST_DEADLINE_TEST_BUDGET * 3 / 4,
            "a wait leaves the rest of the budget, not a fresh one"
        );

        tokio::time::sleep(REQUEST_DEADLINE_TEST_BUDGET).await;
        assert_eq!(deadline.remaining(), Duration::ZERO);
        assert!(deadline.is_spent(), "the budget does not go negative");
        Ok(())
    }

    /// The whole budget a stalled publication wait reports, and the bound the wait itself
    /// ends at: the remainder of the deadline the request carries.
    const STALLED_PUBLICATION_BUDGET: Duration = Duration::from_secs(1);

    /// A publication wait over a complete publication behind the tree does not run into
    /// the answer reserve the request's deadline carries: a request with less than the
    /// reserve left answers from that publication at once, marked stale.
    #[tokio::test]
    async fn a_publication_wait_keeps_the_answer_reserve_of_the_deadline_the_request_carries()
    -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("debug")
            .install()?;
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        // The tree moves past the publication, so the read waits for a rebuild that the
        // stopped supervisor never runs.
        fs::write(directory.path().join("lantern.rs"), "pub fn lantern() {}\n")?;
        server
            .validation
            .observed_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let deadline = RequestDeadline::starting(STALLED_PUBLICATION_BUDGET);
        // An earlier wait in the same request took half of it.
        tokio::time::sleep(STALLED_PUBLICATION_BUDGET / 2).await;

        let started = std::time::Instant::now();
        let resolved = server
            .published_workspace(rift_protocol::error::ErrorPhase::Read, deadline)
            .await?;
        let waited = started.elapsed();

        assert!(
            waited < STALLED_PUBLICATION_BUDGET / 2,
            "the wait keeps the request's answer reserve, not a fresh budget: {waited:?}"
        );
        assert!(!resolved.verified_current);
        assert_eq!(resolved.published.epoch, 0);
        assert!(
            matches!(
                &resolved.stale,
                Some(ReadWarning::StaleIndex { detail, .. }) if detail.contains("lantern.rs")
            ),
            "the answer names the publication behind the tree: {:?}",
            resolved.stale
        );
        let records = drain.queued_records();
        for event in [
            "request capture compared with publication",
            "request capture requested a rebuild",
            "request waiting for publication",
            "request answers from the publication behind the tree",
        ] {
            assert!(
                records.iter().any(|record| record.message() == event),
                "the wait records its active stage: {event}\n{records:#?}"
            );
        }
        let waiting = records
            .iter()
            .find(|record| record.message() == "request waiting for publication")
            .ok_or("the request records its publication wait before the deadline")?;
        let fields: serde_json::Value = serde_json::from_str(waiting.fields())?;
        assert_eq!(fields["published_epoch"], "0", "{waiting:?}");
        assert!(
            fields.get("observed_epoch").is_some() && fields.get("superseded_epoch").is_some(),
            "{waiting:?}"
        );
        Ok(())
    }

    /// A request budget far past the freshness window and the answer reserve.
    const PENDING_REBUILD_BUDGET: Duration = Duration::from_secs(30);

    /// How long one read under `budget` takes to answer stale from the first publication,
    /// naming `lantern.rs` ahead of it.
    async fn stale_read_elapsed(server: &RiftMcp, budget: Duration) -> TestResult<Duration> {
        let started = std::time::Instant::now();
        let resolved = server
            .published_workspace(
                rift_protocol::error::ErrorPhase::Read,
                RequestDeadline::starting(budget),
            )
            .await?;
        assert_eq!(resolved.published.epoch, 0);
        assert!(
            matches!(
                &resolved.stale,
                Some(ReadWarning::StaleIndex { detail, .. }) if detail.contains("lantern.rs")
            ),
            "the answer names the publication behind the tree: {:?}",
            resolved.stale
        );
        Ok(started.elapsed())
    }

    /// A read whose answer reserve left no room to wait says nothing about the pending
    /// rebuild, so a later read with room still gives it the freshness window.
    #[tokio::test]
    async fn a_read_that_could_not_wait_leaves_the_freshness_window_to_a_later_read() -> TestResult
    {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        fs::write(directory.path().join("lantern.rs"), "pub fn lantern() {}\n")?;

        let unwaited = stale_read_elapsed(server, Duration::from_secs(1)).await?;
        assert!(
            unwaited < super::STALE_FRESHNESS_WAIT,
            "a budget inside the answer reserve does not wait: {unwaited:?}"
        );
        let waited = stale_read_elapsed(server, PENDING_REBUILD_BUDGET).await?;
        assert!(
            waited >= super::STALE_FRESHNESS_WAIT,
            "the first read with room gives the rebuild its window: {waited:?}"
        );
        Ok(())
    }

    /// Whether the watcher has reported an edit by the time the next read captures it.
    #[derive(Clone, Copy)]
    enum EditReport {
        /// The read sees the edit through its own capture alone.
        Unreported,
        /// An observation naming the edited path came first.
        Reported,
    }

    /// An edit made after a read fell back asks for a rebuild of its own, so the next read
    /// waits one freshness window again, and the read after that does not.
    async fn an_edit_after_a_stale_fallback_waits_one_window(report: EditReport) -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let stale_read = || stale_read_elapsed(server, PENDING_REBUILD_BUDGET);
        fs::write(directory.path().join("lantern.rs"), "pub fn lantern() {}\n")?;
        stale_read().await?;

        fs::write(directory.path().join("ember.rs"), "pub fn ember() {}\n")?;
        if matches!(report, EditReport::Reported) {
            server
                .validation
                .observe_paths([CoreProjectPath::new("ember.rs")?])?;
        }
        let after_edit = stale_read().await?;
        assert!(
            after_edit >= super::STALE_FRESHNESS_WAIT,
            "the rebuild the new edit asked for gets its window: {after_edit:?}"
        );
        assert!(
            after_edit < super::STALE_FRESHNESS_WAIT + UNWAITED_READ_MAX,
            "the wait is one window, not the request budget: {after_edit:?}"
        );
        let repeated = stale_read().await?;
        assert!(
            repeated < super::STALE_FRESHNESS_WAIT,
            "a later read of the same pending rebuild does not wait again: {repeated:?}"
        );
        Ok(())
    }

    /// The read's own capture is enough to tell a new edit from the pending rebuild an
    /// earlier read gave up on: no watcher report names the edit.
    #[tokio::test]
    async fn an_unreported_edit_after_a_stale_fallback_gets_its_own_freshness_window() -> TestResult
    {
        an_edit_after_a_stale_fallback_waits_one_window(EditReport::Unreported).await
    }

    /// A watcher report of the new edit changes nothing: the edit still gets one window.
    #[tokio::test]
    async fn a_reported_edit_after_a_stale_fallback_gets_its_own_freshness_window() -> TestResult {
        an_edit_after_a_stale_fallback_waits_one_window(EditReport::Reported).await
    }

    /// A read during an unpublished rename answers from the publication before it, with
    /// the hit at the old path and a `stale_index` warning naming both paths, and does not
    /// fail.
    #[tokio::test]
    async fn a_read_during_an_unpublished_rename_answers_stale_from_the_old_path() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        fs::rename(
            directory.path().join("lib.rs"),
            directory.path().join("moved.rs"),
        )?;
        let answer = search_symbols(server, "beacon").await?;
        let paths: Vec<_> = answer
            .results
            .iter()
            .map(|hit| hit.path.as_ref().map(|path| path.0.clone()))
            .collect();
        assert_eq!(paths, [Some("lib.rs".to_owned())], "{answer:?}");
        assert!(
            answer.warnings.iter().any(|warning| matches!(
                warning,
                ReadWarning::StaleIndex { detail, .. }
                    if detail.contains("lib.rs") && detail.contains("moved.rs")
            )),
            "{:?}",
            answer.warnings
        );
        Ok(())
    }

    /// The first read that meets a pending rebuild over a complete publication waits its
    /// freshness window, far short of the request budget, and every later read of the same
    /// pending rebuild answers stale without waiting.
    #[tokio::test]
    async fn a_second_read_of_one_pending_rebuild_answers_stale_without_waiting() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        // The tree moves past the publication, so each read waits for a rebuild that the
        // stopped supervisor never runs.
        fs::write(directory.path().join("lantern.rs"), "pub fn lantern() {}\n")?;
        let stale_read = || stale_read_elapsed(server, PENDING_REBUILD_BUDGET);

        let first = stale_read().await?;
        assert!(
            first >= super::STALE_FRESHNESS_WAIT,
            "the first read gives the pending rebuild its freshness window: {first:?}"
        );
        assert!(
            first < super::STALE_FRESHNESS_WAIT + UNWAITED_READ_MAX,
            "the first read waits the freshness window, not the request budget: {first:?}"
        );
        let second = stale_read().await?;
        assert!(
            second < super::STALE_FRESHNESS_WAIT,
            "a later read of the same pending rebuild does not wait again: {second:?}"
        );
        Ok(())
    }

    /// A publication wait with no publication to answer from ends at the request's own
    /// deadline, and its refusal names the whole budget the request was given.
    #[tokio::test]
    async fn a_publication_wait_ends_at_the_deadline_the_request_carries() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("debug")
            .install()?;
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        // The configuration moves past the publication, so its policy no longer holds and
        // the read waits for a rebuild that the stopped supervisor never runs.
        super::hermetic_workspace(directory.path(), "\n# moved\n")?;
        server
            .validation
            .observed_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let deadline = RequestDeadline::starting(STALLED_PUBLICATION_BUDGET);
        // An earlier wait in the same request took half of it.
        tokio::time::sleep(STALLED_PUBLICATION_BUDGET / 2).await;

        let started = std::time::Instant::now();
        let Err(error) = server
            .published_workspace(rift_protocol::error::ErrorPhase::Read, deadline)
            .await
        else {
            return Err("a rebuild nothing runs spends the request's remaining budget".into());
        };
        let waited = started.elapsed();

        assert!(
            waited < STALLED_PUBLICATION_BUDGET,
            "the wait ends at the request's deadline, not a fresh budget: {waited:?}"
        );
        assert!(
            error
                .to_string()
                .contains(&format!("{}ms", STALLED_PUBLICATION_BUDGET.as_millis())),
            "the refusal names the whole budget the request was given: {error:?}"
        );
        let records = drain.queued_records();
        for event in [
            "request capture compared with publication",
            "request waiting for publication",
            "a request spent its whole readiness budget",
            "operations in flight",
        ] {
            assert!(
                records.iter().any(|record| record.message() == event),
                "the wait records its active stage: {event}\n{records:#?}"
            );
        }
        Ok(())
    }

    /// A project whose rebuild has not published answers every tool from its last
    /// complete publication, and each answer carries the `stale_index` warning.
    #[tokio::test]
    async fn a_preparing_project_answers_from_its_last_publication_marked_stale() -> TestResult {
        use rift_protocol::query::{QueryAnswer, RdfTerm};

        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = 'stale_fixture'\nversion = '1.0.0'\n[lib]\npath = 'lib.rs'\n",
        )?;
        super::hermetic_workspace(directory.path(), "[server]\nreadiness_timeout = \"1s\"\n")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let published = current_publication(server).await;
        let beacon = captured_traversal_seed(&published.reads, "beacon")?;
        fs::write(directory.path().join("lib.rs"), "pub fn replacement() {}\n")?;
        server
            .validation
            .observe_paths([CoreProjectPath::new("lib.rs")?])?;
        let is_stale = |warning: &ReadWarning| matches!(warning, ReadWarning::StaleIndex { .. });

        let search = tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(server, "beacon"))
            .await
            .map_err(|_| "a stale read must resolve inside the readiness bound")??;
        assert_eq!(search.results.len(), 1, "{search:?}");
        assert!(
            format!("{:?}", search.results[0]).contains("\"beacon\""),
            "the answer holds the published beacon: {search:?}"
        );
        assert!(search.warnings.iter().any(is_stale), "{search:?}");

        let answer = super::LIST_DEADLINE
            .scope(
                RequestDeadline::starting(Duration::from_secs(1)),
                server.graph_query(serde_json::from_value(json!({
                    "query": format!("SELECT ?name {{ <{beacon}> :name ?name }}")
                }))?),
            )
            .await?
            .0;
        let rift_protocol::query::QueryReadResult::Results(result) = &answer.result else {
            return Err("a stale publication still answers graph reads".into());
        };
        assert!(
            matches!(&result.answer, QueryAnswer::Bindings { bindings, .. }
                if bindings.len() == 1
                    && matches!(&bindings[0]["name"], RdfTerm::Literal { value, .. }
                        if value == "beacon")),
            "the graph answer holds the published beacon: {result:?}"
        );
        assert!(result.warnings.iter().any(is_stale), "{result:?}");
        assert_eq!(server.published.read().await.current.epoch, 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_read_answers_matching_content_while_publication_is_stalled() -> TestResult {
        let (_directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        // An observation without changed bytes needs no new publication for a read.
        server
            .validation
            .observed_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let answer = tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(server, "beacon"))
            .await
            .map_err(|_| "matching content must answer without a publication")??;
        assert_eq!(answer.results.len(), 1, "the publication answers");
        assert!(
            stale_index_of(&answer.warnings).is_err(),
            "matching content must not warn stale: {:?}",
            answer.warnings
        );
        Ok(())
    }

    /// The server watches no path, so the epoch the detail names is the one the initial
    /// build published.
    #[tokio::test]
    async fn a_stall_after_the_epoch_settled_names_unfinished_validation() -> TestResult {
        let (_directory, assembled) = unsupervised_fixture().await?;

        let detail = assembled
            .server
            .readiness_stall(Duration::from_millis(25))
            .await;

        assert!(detail.contains("the index settled at epoch 0"), "{detail}");
        assert!(
            detail.contains("workspace validation did not finish"),
            "{detail}"
        );
        assert!(detail.contains("capture and rebuild records"), "{detail}");
        assert!(detail.contains("25ms"), "{detail}");
        Ok(())
    }

    #[tokio::test]
    async fn a_read_refuses_at_once_when_the_supervisor_has_stopped() -> TestResult {
        let (_directory, server) = fixture().await?;
        server
            .validation
            .observed_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        server
            .validation
            .supervisor_running
            .store(false, std::sync::atomic::Ordering::Release);

        // The readiness budget is thirty seconds; a real-clock test that reached it would
        // take that long, so refusing without waiting is what this asserts.
        let refused_at = std::time::Instant::now();
        let error = search_symbols(&server, "beacon")
            .await
            .expect_err("a stopped supervisor must refuse the read");

        assert!(
            refused_at.elapsed() < Duration::from_secs(5),
            "the refusal must not wait out the readiness budget: {:?}",
            refused_at.elapsed()
        );
        assert!(
            error.message.contains("the index supervisor stopped"),
            "{error:?}"
        );
        assert!(
            error.message.contains("restart the workspace server"),
            "{error:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_read_after_a_supervisor_panic_names_the_panic() -> TestResult {
        let (_directory, server) = fixture().await?;
        server
            .validation
            .observed_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        server
            .validation
            .supervisor_panic
            .set("tried to drop a ref to Id(1), but no such span exists!".to_owned())
            .map_err(|_| "the supervisor panic is recorded once")?;
        server
            .validation
            .supervisor_running
            .store(false, std::sync::atomic::Ordering::Release);

        let error = search_symbols(&server, "beacon")
            .await
            .expect_err("a stopped supervisor must refuse the read");

        assert!(
            error.message.contains(
                "the index supervisor stopped after a panic (tried to drop a ref to Id(1), \
                 but no such span exists!)"
            ),
            "{error:?}"
        );
        Ok(())
    }

    /// A read answers two contents for the requested URI: compact text, then the JSON body.
    #[tokio::test]
    async fn map_answers_compact_text_then_json() -> TestResult {
        let (_directory, server) = fixture().await?;
        let answer = server.read_map("rift://map").await?;
        assert_eq!(answer.contents.len(), 2, "{:?}", answer.contents);
        let compact = resource_compact_text(&answer, "rift://map")?;
        assert!(compact.starts_with("workspace"), "{compact}");
        let body: serde_json::Value =
            serde_json::from_str(&resource_json_text(&answer, "rift://map")?)?;
        assert!(body["languages"].is_array(), "{body}");
        Ok(())
    }

    #[tokio::test]
    async fn map_counts_and_settings_keep_their_accepted_publication() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;

        let first = server.read_map("rift://map").await?;
        super::hermetic_workspace(directory.path(), "[languages.rust]\nenabled = false\n")?;
        fs::write(directory.path().join("late.rs"), "pub fn late() {}\n")?;
        let next = server.read_map("rift://map").await?;
        let json = resource_json_text(&next, "rift://map")?;
        assert_eq!(json, resource_json_text(&first, "rift://map")?);

        let value: serde_json::Value = serde_json::from_str(&json)?;
        let rust = value["languages"]
            .as_array()
            .and_then(|languages| {
                languages
                    .iter()
                    .find(|language| language["language"] == "rust")
            })
            .ok_or("map reports Rust configuration and counts")?;
        assert_eq!(rust["files"], 1);
        assert_eq!(rust["symbols"], 1);
        assert_eq!(rust["enabled"], true);
        assert_eq!(
            value["configuration_revision"].as_str().map(str::len),
            Some(8)
        );
        Ok(())
    }

    /// Parenthesis nesting past the shipped syntax depth bound of 512.
    const DEEP_NESTING: usize = 600;

    /// A Rust source whose syntax tree runs deeper than the provider accepts.
    fn deep_source() -> String {
        format!(
            "pub fn deep() -> i32 {{ {open}1{close} }}\n",
            open = "(".repeat(DEEP_NESTING),
            close = ")".repeat(DEEP_NESTING),
        )
    }

    /// The project paths the hits on one search page name.
    fn hit_paths(answer: &serde_json::Value) -> Vec<&str> {
        answer["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|hit| hit["path"].as_str())
            .collect()
    }

    /// The build runs on the blocking pool, so only a process-wide subscriber sees its
    /// records.
    #[tokio::test]
    async fn a_file_past_a_syntax_bound_is_named_in_the_logs_and_the_rest_serves() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(directory.path().join("src/deep.rs"), deep_source())?;
        super::hermetic_workspace(directory.path(), "")?;

        // The per-file records are `info`, below the workspace's default capture: an index
        // sync reports these files itself, so the test captures the index target at `info`.
        let capture = "rift=warn,rift_index=info";
        // The runtime falls back to its default targets on a filter it cannot parse; the
        // test refuses one instead.
        rift_tracing::validate_log_filter(capture)?;
        let (_runtime, drain) =
            rift_tracing::TracingRuntime::builder(rift_tracing::StderrAudience::ServerLog)
                .capture(capture)
                .install()?;
        let drain = drain.ok_or("a capture filter returns a drain")?;

        let storage = crate::storage::WorkspaceStorage::open(directory.path()).await?;
        let store = storage.logs();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let drain_task = tokio::spawn(drain.run(Arc::clone(&store), 10_000, cancellation.clone()));
        let server = RiftMcp::build_settled_with_storage(
            directory.path(),
            WorkspaceIndexLimits::default(),
            storage,
            crate::identity::BuildCheckout::Unversioned,
        )
        .await?;

        let kept = serde_json::to_value(run_search(&server, "beacon").await?)?;
        assert!(hit_paths(&kept).contains(&"src/lib.rs"), "{kept:#}");
        let absent = serde_json::to_value(run_search(&server, "deep").await?)?;
        assert!(
            !hit_paths(&absent).contains(&"src/deep.rs"),
            "the deep file answers no search: {absent:#}"
        );

        cancellation.cancel();
        drain_task.await?;
        let records = store
            .reader()
            .connect()?
            .recent(&rift_tracing::LogQuery::newest(500))?;
        let text = format!("{records:?}");
        assert!(
            text.contains("file left out of the index")
                && text.contains("src/deep.rs")
                && text.contains("syntax tree depth exceeds accepted limit 512"),
            "the logs must name the left-out file and its bound: {text}"
        );
        Ok(())
    }

    /// A compaction the server runs holds the index's writer, not the publication: while it
    /// is mid-way, a rebuild takes the publication's write lock at once and a search answers
    /// from the publication.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_served_compaction_leaves_the_publication_to_rebuilds_and_reads() -> TestResult {
        use rift_protocol::lock::IndexCompactStep;

        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        let storage = crate::storage::WorkspaceStorage::open(directory.path()).await?;
        let server = RiftMcp::build_settled_with_storage(
            directory.path(),
            WorkspaceIndexLimits::default(),
            storage,
            crate::identity::BuildCheckout::Unversioned,
        )
        .await?;

        let (reached, reached_here) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let compacting = server.clone();
        let compaction = tokio::spawn(async move {
            // Holds the compaction inside its write, after the first merge started.
            let hold = move |step: IndexCompactStep| {
                if step == IndexCompactStep::Documents {
                    // The test fails on its own bounds when either end is gone.
                    reached.send(()).ok();
                    released
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recv_timeout(Duration::from_secs(30))
                        .ok();
                }
            };
            compacting.compact_served(&hold).await
        });
        tokio::task::spawn_blocking(move || reached_here.recv_timeout(Duration::from_secs(30)))
            .await??;

        let published = Arc::clone(&server.published);
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || drop(published.blocking_write())),
        )
        .await
        .map_err(|_| "a rebuild waits for the publication behind the compaction")??;
        let answer = tokio::time::timeout(Duration::from_secs(5), run_search(&server, "beacon"))
            .await
            .map_err(|_| "a search waits behind the compaction")??;
        let answer = serde_json::to_value(answer)?;
        assert!(hit_paths(&answer).contains(&"src/lib.rs"), "{answer:#}");

        release.send(())?;
        compaction.await??;
        Ok(())
    }

    /// Stops the index supervisor and waits until every blocking operation has returned its
    /// worker permit. Cancelling the supervisor leaves a scan already on the pool running to
    /// its end, so only the returned permits say that no scan can still write a record.
    async fn stop_index_work(server: &RiftMcp) -> TestResult {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        server.index_supervisor().shutdown(deadline).await?;
        let workers = u32::try_from(server.server_configuration().await.num_workers)?;
        let permits = server.blocking.operations.acquire_many(workers);
        drop(tokio::time::timeout_at(deadline, permits).await??);
        Ok(())
    }

    /// A file past `[providers.syntax] max_file` stays in the index as text under the
    /// default `[search.text] large_files = "split"`, so every record naming it says it is
    /// held unparsed, with the fields a left-out file's record carries, and no record calls
    /// it left out.
    ///
    /// The startup preparation records the file once. Its configuration file stays below
    /// the same bound, so only the requested source path receives the warning.
    #[tokio::test]
    async fn a_file_past_max_file_is_logged_as_held_unparsed() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        let wide = format!("pub fn wide() {{}}\n{}", "// wide_marker\n".repeat(8));
        let wide_bytes = wide.len();
        fs::write(directory.path().join("src/wide.rs"), wide)?;
        super::hermetic_workspace(
            directory.path(),
            "[providers.syntax]\nmax_file = \"128b\"\n",
        )?;

        // The per-file records are `info`, below the workspace's default capture: an index
        // sync reports these files itself, so the test captures the index target at `info`.
        let capture = "rift=warn,rift_index=info";
        // The runtime falls back to its default targets on a filter it cannot parse; the
        // test refuses one instead.
        rift_tracing::validate_log_filter(capture)?;
        let (_runtime, drain) =
            rift_tracing::TracingRuntime::builder(rift_tracing::StderrAudience::ServerLog)
                .capture(capture)
                .install()?;
        let drain = drain.ok_or("a capture filter returns a drain")?;

        let storage = crate::storage::WorkspaceStorage::open(directory.path()).await?;
        let store = storage.logs();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let drain_task = tokio::spawn(drain.run(Arc::clone(&store), 10_000, cancellation.clone()));
        let server = RiftMcp::build_settled_with_storage(
            directory.path(),
            WorkspaceIndexLimits::default(),
            storage,
            crate::identity::BuildCheckout::Unversioned,
        )
        .await?;

        let held = serde_json::to_value(search_after_population(&server, "wide_marker").await?)?;
        assert!(
            hit_paths(&held).contains(&"src/wide.rs"),
            "the held file's text answers search: {held:#}"
        );

        stop_index_work(&server).await?;
        cancellation.cancel();
        drain_task.await?;
        let records = store
            .reader()
            .connect()?
            .recent(&rift_tracing::LogQuery::newest(500).for_component("index"))?;
        let text = format!("{records:?}");
        let named: Vec<&rift_tracing::StoredLogRecord> = records
            .iter()
            .filter(|stored| {
                serde_json::from_str::<serde_json::Value>(stored.record().fields())
                    .is_ok_and(|fields| fields["path"] == "src/wide.rs")
            })
            .collect();
        assert_eq!(
            named.len(),
            1,
            "preparation records the held file once: {text}"
        );
        for record in named {
            assert_eq!(
                record.record().message(),
                "file held unparsed in the index",
                "{record:#?}"
            );
            assert_eq!(record.record().level(), "info", "{record:#?}");
            assert_eq!(record.record().operation(), "index.build", "{record:#?}");
            let fields: serde_json::Value = serde_json::from_str(record.record().fields())?;
            let reason = fields["reason"].as_str().unwrap_or_default();
            assert!(
                reason.contains(&format!(
                    "source bytes {wide_bytes} exceed accepted limit 128"
                )),
                "the record names the bound the file crossed: {record:#?}"
            );
        }
        assert!(
            !text.contains("file left out of the index"),
            "no file in this workspace is left out: {text}"
        );
        Ok(())
    }

    /// The record one ranked phase raises says what the query was shaped like and
    /// never what it said. An operator reading `rift server logs` learns the phase, the
    /// byte length, the member count, and whether the parser narrowed; the caller's
    /// own words stay out of the store.
    #[tokio::test]
    async fn a_ranked_phase_records_the_query_shape_and_not_its_text() -> TestResult {
        /// A term no fixture source carries, so finding it in the store would mean
        /// the record carried the caller's text.
        const SECRET_TERM: &str = "zzquixotic";

        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;

        let (_recorder, drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_mcp=debug")
            .install()?;
        let storage = crate::storage::WorkspaceStorage::open(directory.path()).await?;
        let store = storage.logs();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let drain_task = tokio::spawn(drain.run(Arc::clone(&store), 10_000, cancellation.clone()));
        let server = RiftMcp::build_settled_with_storage(
            directory.path(),
            WorkspaceIndexLimits::default(),
            storage,
            crate::identity::BuildCheckout::Unversioned,
        )
        .await?;

        let _answered = run_search(&server, SECRET_TERM).await?;
        cancellation.cancel();
        drain_task.await?;
        let records = store
            .reader()
            .connect()?
            .recent(&rift_tracing::LogQuery::newest(500).for_component("search"))?;
        let answered = format!("{records:?}");
        assert!(
            answered.contains("ranking the full-text store for one query phase"),
            "the ranked phase raises its own record: {answered}"
        );
        assert!(
            answered.contains("precise") && answered.contains("query_bytes"),
            "the record carries the phase and the query's byte length: {answered}"
        );
        assert!(
            !answered.contains(SECRET_TERM),
            "the record must not carry the caller's own text: {answered}"
        );
        Ok(())
    }

    /// Under `[search.text] large_files = "split"`, the default, a whole-file row as large
    /// as a `max_chunk` above the old 1mb unit bound lands in the lexical index: the store
    /// takes every row a `max_chunk` the configuration accepts can derive, so the file's
    /// text answers `search`, its declaration answers `search` by name and `symbols`, and
    /// no unit is recorded as left out. The lexical commit runs on the building task, so
    /// the thread-local subscriber sees every record it raises.
    #[tokio::test]
    async fn a_file_row_as_large_as_max_chunk_answers_search_and_its_declaration_serves()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        let blob = format!(
            "pub const BLOB: &str = \"{}\";\n// lantern harbor\n",
            "b".repeat(1 << 20)
        );
        fs::write(directory.path().join("src/blob.rs"), blob)?;
        super::hermetic_workspace(directory.path(), "[search.text]\nmax_chunk = \"2mb\"\n")?;
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;

        let kept = serde_json::to_value(run_search(&server, "beacon").await?)?;
        assert!(hit_paths(&kept).contains(&"src/lib.rs"), "{kept:#}");
        let text = serde_json::to_value(search_after_population(&server, "lantern harbor").await?)?;
        assert!(
            hit_paths(&text).contains(&"src/blob.rs"),
            "the whole-file row answers: {text:#}"
        );
        let named = serde_json::to_value(search_after_population(&server, "BLOB").await?)?;
        let named_hits = named["results"].as_array().ok_or("results are an array")?;
        assert!(
            named_hits
                .iter()
                .any(|hit| hit["hit"]["symbol"]["name"] == json!("BLOB")),
            "{named:#}"
        );
        let symbol = search_symbols(&server, "BLOB").await?;
        assert_eq!(symbol.results.len(), 1, "{symbol:?}");
        for record in drain.queued_records() {
            assert!(
                !record.message().contains("lexical unit left out"),
                "no unit is left out: {}",
                record.fields()
            );
        }
        Ok(())
    }

    /// Writes the large-file tree the two strategies are proven over: a small parsed file,
    /// a parsed file past a 1kb `max_chunk`, and a file past an 8kb `max_file`, under the
    /// `[search.text]` lines `text` adds.
    fn large_file_workspace(root: &std::path::Path, text: &str) -> TestResult {
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), "pub fn beacon() {}\n")?;
        let blob = format!(
            "pub const BLOB: &str = \"{}\";\n// harbor lantern\n",
            "b".repeat(3_000)
        );
        fs::write(root.join("src/blob.rs"), blob)?;
        let huge = format!(
            "pub const HUGE: &str = \"{}\";\n// harbor relay\n",
            "h".repeat(9_000)
        );
        fs::write(root.join("src/huge.rs"), huge)?;
        let configuration = format!(
            "[providers.syntax]\nmax_file = \"8kb\"\n\n[search.text]\nmax_chunk = \"1kb\"\n{text}"
        );
        super::hermetic_workspace(root, &configuration)?;
        Ok(())
    }

    /// The paths of an answer's hits, in answer order.
    fn answered_paths(answer: &SearchResult) -> Vec<&str> {
        answer
            .results
            .iter()
            .filter_map(|hit| hit.path.as_ref().map(|path| path.0.as_str()))
            .collect()
    }

    /// Under `[search.text] large_files = "split"`, the default, a file past `max_chunk`
    /// answers search from its chunk rows and its declaration answers `symbols`, and a
    /// file past `[providers.syntax] max_file` is held as text the provider does not parse:
    /// its text answers a `pattern`, and no answer names it (D37): the index build records it
    /// in the log, as a file the source policy excludes is outside every answer.
    /// The store takes every row a `max_chunk` the configuration accepts can derive, so no
    /// row of either file is left out of the lexical index, and the capture agrees with
    /// the index on the held text.
    #[tokio::test]
    async fn split_answers_files_past_the_chunk_and_the_parse_bounds() -> TestResult {
        let directory = tempfile::tempdir()?;
        large_file_workspace(directory.path(), "")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;

        let lantern = search_after_population(&server, "lantern").await?;
        assert!(
            answered_paths(&lantern).contains(&"src/blob.rs"),
            "a chunk row answers: {lantern:?}"
        );
        let params: SearchParams =
            serde_json::from_value(json!({"pattern": "harbor \\w+", "target": "file"}))?;
        let answer = server.answered_search(Parameters(params)).await?.0;
        assert_eq!(answered_paths(&answer), ["src/blob.rs", "src/huge.rs"]);
        assert!(
            !answer.warnings.iter().any(|warning| matches!(
                warning,
                ReadWarning::LargeFileUnparsed { .. } | ReadWarning::SourceUnavailable { .. }
            )),
            "a file a bound left unparsed reaches no answer: {:?}",
            answer.warnings
        );
        assert!(
            !answer
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::StaleIndex { .. })),
            "the capture reads the held text as the build did: {:?}",
            answer.warnings
        );
        assert_eq!(search_symbols(&server, "BLOB").await?.results.len(), 1);
        let huge = search_symbols(&server, "HUGE").await?;
        assert!(
            huge.results.is_empty(),
            "no declaration of huge.rs was extracted"
        );
        assert!(
            !huge.warnings.iter().any(|warning| matches!(
                warning,
                ReadWarning::LargeFileUnparsed { .. } | ReadWarning::SourceUnavailable { .. }
            )),
            "{:?}",
            huge.warnings
        );
        Ok(())
    }

    /// Under `large_files = "skip"`, a file past `max_chunk` leaves text search and an
    /// answer whose `paths` reach it counts it in `large_file_skipped`, while its
    /// declaration still answers `symbols`; a file past `max_file` leaves the index.
    #[tokio::test]
    async fn skip_answers_with_the_count_of_the_files_it_leaves_out() -> TestResult {
        let directory = tempfile::tempdir()?;
        large_file_workspace(directory.path(), "large_files = \"skip\"\n")?;
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='large_file_fixture'\nversion='1.0.0'\n[lib]\npath='src/blob.rs'\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;

        let params: SearchParams =
            serde_json::from_value(json!({"pattern": "harbor \\w+", "target": "file"}))?;
        let answer = server.answered_search(Parameters(params)).await?.0;
        assert!(answer.results.is_empty(), "{answer:?}");
        assert!(
            answer
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::LargeFileSkipped { skipped: 2, .. })),
            "{:?}",
            answer.warnings
        );
        let (published, _) = crate::validation::read_published(&server.published)
            .await
            .snapshot();
        let answer = published
            .reads
            .lookup_symbol(&serde_json::from_value(json!({
                "name": "BLOB", "language": "rust"
            }))?)?;
        let id = answer.hits[0]
            .symbol
            .fqdn
            .as_ref()
            .ok_or("declared BLOB identity required")?;
        let id = rift_protocol::read::SymbolFqdn::parse(id.as_str())?;
        let request = serde_json::from_value(json!({"fqdn": id}))?;
        drop(published);
        let super::Json(mut symbols) = server
            .symbols(Parameters(request), rmcp::model::Extensions::default())
            .await
            .map_err(rmcp::ErrorData::from)?;
        let rift_protocol::mcp_symbol::SymbolResult::Found(found) = symbols.symbols.remove(0)
        else {
            return Err("the parsed BLOB declaration remains retrievable".into());
        };
        assert_eq!(found.symbol.name, "BLOB");
        assert_eq!(found.declarations.len(), 1);
        assert_eq!(
            found.declarations[0]
                .binding
                .path
                .as_ref()
                .map(|path| path.0.as_str()),
            Some("src/blob.rs")
        );
        let facets = server
            .read_symbol_facets(rift_protocol::read::FacetsParams::of(id.clone()))
            .await?
            .0;
        assert_eq!(&facets.fqdn, &id, "{facets:?}");
        assert!(
            facets
                .declarations
                .first()
                .is_some_and(|declaration| declaration
                    .facet
                    .span
                    .unit
                    .as_str()
                    .ends_with("src/blob.rs")
                    && declaration.facet.source.text.contains("BLOB")),
            "{facets:?}"
        );
        assert!(search_symbols(&server, "HUGE").await?.results.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_supervisor_reports_that_it_stopped() -> TestResult {
        let (_directory, server) = fixture().await?;
        assert!(
            server
                .validation
                .supervisor_running
                .load(std::sync::atomic::Ordering::Acquire),
            "a built server runs its supervisor"
        );

        let stopped = server.validation.changed.notified();
        tokio::pin!(stopped);
        stopped.as_mut().enable();
        server.validation.cancellation.cancel();
        let handle = server.validation.task.lock().await.take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        stopped.as_mut().await;

        assert!(
            !server
                .validation
                .supervisor_running
                .load(std::sync::atomic::Ordering::Acquire),
            "a supervisor that ended must say so"
        );
        Ok(())
    }

    #[tokio::test]
    async fn symbols_records_final_registered_failure_on_the_request_span() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("debug")
            .install()?;
        let (_directory, server, id) = Box::pin(canonical_fixture()).await?;
        let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let service = server.serve(server_transport).await?;
            service.waiting().await?;
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        });
        let client = ().serve(client_transport).await?;
        let negotiated_version = client
            .peer_info()
            .ok_or("initialize must advertise server information")?
            .protocol_version
            .clone();
        let response = client
            .call_tool(
                CallToolRequestParams::new("symbols")
                    .with_arguments(arguments(&json!({"fqdn": id}))?),
            )
            .await?;
        assert_ne!(response.is_error, Some(true));
        for parameters in [
            json!({"fqdn": id, "max_results": 0}),
            json!({"fqdn": id, "max_results": false}),
        ] {
            let refused = client
                .call_tool(
                    CallToolRequestParams::new("symbols").with_arguments(arguments(&parameters)?),
                )
                .await?;
            assert_error_result(&refused, "invalid_request")?;
        }
        client.cancel().await?;
        server_task.await?.map_err(std::io::Error::other)?;
        let metrics = recorder.metrics();
        drop(recorder);
        let records = drain.queued_records();
        let completed = records
            .iter()
            .filter(|record| record.message() == "tool request completed")
            .map(|record| serde_json::from_str::<serde_json::Value>(record.fields()))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(completed.len(), 3, "{records:#?}");
        let closed = completed
            .iter()
            .map(|fields| {
                assert_eq!(fields["root_span"]["name"], "mcp.request");
                &fields["root_span"]["fields"]
            })
            .collect::<Vec<_>>();
        assert_eq!(closed.len(), 3, "{records:#?}");
        for fields in &closed {
            assert_eq!(fields["component"], "mcp");
            assert_eq!(fields["operation"], "tools/call");
            assert!(fields["request_id"].as_str().is_some());
            assert_eq!(fields["gen_ai.tool.name"], "symbols");
        }
        for identity in ["rift.server.read_invalid", "rift.mcp.parameter_invalid"] {
            assert_eq!(
                closed
                    .iter()
                    .filter(|fields| fields["error.type"] == identity)
                    .count(),
                1,
                "{closed:#?}"
            );
        }
        assert_eq!(
            closed
                .iter()
                .filter(|fields| fields["error.type"].is_null())
                .count(),
            1,
            "the answered request carries no error identity: {closed:#?}"
        );
        assert_eq!(
            crate::metrics::tests::recorded(
                &metrics,
                "mcp.server.operation.duration",
                &[
                    ("gen_ai.tool.name", "symbols"),
                    ("error.type", "tool_error"),
                    ("mcp.method.name", "tools/call"),
                    ("mcp.protocol.version", negotiated_version.as_str()),
                    ("network.transport", "tcp"),
                ],
            ),
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn traced_read_reconciles_under_an_active_subscriber() -> TestResult {
        let (_recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (_directory, server) = fixture().await?;
        let result = search_symbols(&server, "beacon")
            .await
            .map_err(|error| format!("traced read must serve: {error:?}"))?;
        assert_eq!(result.results.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn build_refuses_when_rift_state_path_is_a_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        fs::write(directory.path().join(".rift"), b"not a directory")?;
        let error = RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default())
            .await
            .expect_err("a blocked state directory refuses startup");
        assert_eq!(error.slug(), errors::index::database_failed::SLUG);
        assert_eq!(
            fs::read(directory.path().join(".rift"))?,
            b"not a directory"
        );
        Ok(())
    }

    #[tokio::test]
    async fn build_refuses_when_database_path_is_a_directory() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        let index = directory.path().join(".rift/index");
        fs::create_dir_all(&index)?;
        let error = RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default())
            .await
            .expect_err("a directory is not an index database");
        assert_eq!(error.slug(), errors::index::database_failed::SLUG);
        assert!(index.is_dir());
        Ok(())
    }

    #[test]
    fn test_collection_configuration_and_environment_reach_index_limits() -> TestResult {
        use rift_core::acceptance::{ConfigurationEnvironment, accept_configuration};
        use rift_protocol::configuration::WorkspaceConfiguration;

        let document = "[source]\ndirectory_depth = 1\n[search]\nresults = 2\nsymbol_alternatives_work = 140\nsymbol_alternatives_lowercase_work = 24\n\
                        [search.lexical]\nmax_content = \"2kb\"\nmax_matches = 3\n\
                        max_documentation = \"4kb\"\n";
        let accepted = accept_configuration::<WorkspaceConfiguration>(
            Some(document),
            &ConfigurationEnvironment::default(),
        )?;
        accepted
            .configuration()
            .validate()
            .expect("validated collection configuration");
        let lexical = super::lexical_index_limits(&accepted.configuration().search);
        assert_eq!(lexical.unit_bytes_max(), 2 << 10);
        assert_eq!(lexical.matches_max(), 3);
        assert_eq!(lexical.documentation_bytes_max(), 4 << 10);

        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("one/two"))?;
        fs::write(
            directory.path().join("one/two/beacon.rs"),
            "pub fn beacon() {}\n",
        )?;
        let mut configuration = crate::validation::ConfigurationState::accept(directory.path());
        configuration.accepted = Ok(accepted.configuration().clone());
        let limits = configuration.index_limits(WorkspaceIndexLimits::default())?;
        assert_eq!(limits.results_max(), 2);
        assert_eq!(limits.symbol_alternatives_work_max(), 140);
        assert_eq!(limits.symbol_alternatives_lowercase_work(), 24);
        let visibility = rift_core::SourceVisibility::default();
        let text = rift_core::TextFileInclusion::default();
        let refused =
            rift_index::WorkspaceIndex::build(directory.path(), limits, &visibility, &text)
                .expect_err("directory beyond configured depth");
        assert_eq!(refused.slug(), errors::index::workspace_too_deep::SLUG);

        let environment = ConfigurationEnvironment::from_variables([
            ("RIFT_SOURCE_DIRECTORY_DEPTH", "2"),
            ("RIFT_SEARCH_RESULTS", "4"),
            ("RIFT_SEARCH_SYMBOL_ALTERNATIVES_WORK", "327"),
            ("RIFT_SEARCH_SYMBOL_ALTERNATIVES_LOWERCASE_WORK", "12"),
            ("RIFT_SEARCH_LEXICAL_MAX_CONTENT", "8kb"),
            ("RIFT_SEARCH_LEXICAL_MAX_MATCHES", "5"),
            ("RIFT_SEARCH_LEXICAL_MAX_DOCUMENTATION", "16kb"),
        ]);
        let accepted =
            accept_configuration::<WorkspaceConfiguration>(Some(document), &environment)?;
        accepted
            .configuration()
            .validate()
            .expect("validated collection configuration");
        let lexical = super::lexical_index_limits(&accepted.configuration().search);
        assert_eq!(lexical.unit_bytes_max(), 8 << 10);
        assert_eq!(lexical.matches_max(), 5);
        assert_eq!(lexical.documentation_bytes_max(), 16 << 10);
        let before = configuration.clone();
        configuration.accepted = Ok(accepted.configuration().clone());
        assert_ne!(
            before.index_configuration_digest(),
            configuration.index_configuration_digest()
        );
        let limits = configuration.index_limits(WorkspaceIndexLimits::default())?;
        assert_eq!(limits.results_max(), 4);
        assert_eq!(limits.symbol_alternatives_work_max(), 327);
        assert_eq!(limits.symbol_alternatives_lowercase_work(), 12);
        let index =
            rift_index::WorkspaceIndex::build(directory.path(), limits, &visibility, &text)?;
        assert!(
            index
                .file(&CoreProjectPath::new("one/two/beacon.rs")?)
                .is_some()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_configured_read_and_lexical_bounds_reach_search_warnings() -> TestResult {
        let directory = tempfile::tempdir()?;
        for index in 0..3 {
            fs::write(
                directory.path().join(format!("beacon_{index}.rs")),
                "pub fn beacon() {}\n",
            )?;
        }
        super::hermetic_workspace(
            directory.path(),
            "[search]\nresults = 2\n[search.lexical]\nmax_matches = 2\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let answer = search_after_population(&server, "beacon").await?;
        assert_eq!(answer.results.len(), 2);
        assert!(
            answer
                .warnings
                .contains(&ReadWarning::ResultsTruncated { results_max: 2 })
        );
        assert!(
            answer
                .warnings
                .contains(&ReadWarning::LexicalRankingTruncated { matches_max: 2 })
        );
        Ok(())
    }

    #[test]
    fn test_collection_environment_outside_supported_bounds_names_the_field() -> TestResult {
        use rift_core::acceptance::{ConfigurationEnvironment, accept_configuration};
        use rift_protocol::configuration::{ConfigurationViolation, WorkspaceConfiguration};

        for (variable, value, field) in [
            ("RIFT_SOURCE_DIRECTORY_DEPTH", "0", "source.directory_depth"),
            ("RIFT_SEARCH_RESULTS", "10001", "search.results"),
            (
                "RIFT_SEARCH_LEXICAL_MAX_CONTENT",
                "1b",
                "search.lexical.max_content",
            ),
            (
                "RIFT_SEARCH_LEXICAL_MAX_MATCHES",
                "1000001",
                "search.lexical.max_matches",
            ),
            (
                "RIFT_SEARCH_LEXICAL_MAX_DOCUMENTATION",
                "1b",
                "search.lexical.max_documentation",
            ),
        ] {
            let environment = ConfigurationEnvironment::from_variables([(variable, value)]);
            let accepted = accept_configuration::<WorkspaceConfiguration>(None, &environment)?;
            assert!(
                matches!(
                    accepted.configuration().validate(),
                    Err(ConfigurationViolation::LimitOutOfRange { field: refused, .. }) if refused == field
                ),
                "{variable}={value}"
            );
        }
        Ok(())
    }

    fn shipped_search_configuration() -> SearchConfiguration {
        SearchConfiguration::default()
    }

    #[test]
    fn ranking_weights_carry_every_accepted_ranking_key() {
        let search = shipped_search_configuration();
        let weights = super::ranking_weights(&search);
        assert!(
            (weights.share(RankingInputKind::Identifier) - search.ranking.identifier_weight).abs()
                < f64::EPSILON
        );
        assert!(
            (weights.share(RankingInputKind::Lexical) - search.ranking.lexical_weight).abs()
                < f64::EPSILON
        );
        assert!(
            (weights.share(RankingInputKind::History) - search.ranking.history_weight).abs()
                < f64::EPSILON
        );
    }

    /// The shares `[search.ranking]` ships, for the ranking cases that fuse a store
    /// answer.
    fn shipped_weights() -> RankingWeights {
        super::ranking_weights(&shipped_search_configuration())
    }

    /// Whether the store contributed no input at all, so the identifier ranking answers
    /// alone.
    fn ranks_by_identifier_alone(ranking: &super::SearchRanking) -> bool {
        ranking.answer.precise().is_empty() && ranking.answer.broad().is_empty()
    }

    /// One phased ranking that answered nothing.
    fn phased() -> super::PhasedRanking {
        super::PhasedRanking {
            precise: Vec::new(),
            broad: Vec::new(),
            lexical_truncated_at: None,
            file_rows: None,
            history: None,
        }
    }

    /// The one `lexical_ranking_unavailable` detail a ranking carries, or nothing when it
    /// carries none.
    fn unavailable_detail(ranking: &super::SearchRanking) -> Option<&str> {
        ranking.warnings.iter().find_map(|warning| match warning {
            ReadWarning::LexicalRankingUnavailable { detail } => Some(detail.as_str()),
            _ => None,
        })
    }

    #[test]
    fn a_settled_store_holding_another_tree_asks_the_request_to_recapture() {
        assert!(
            super::ranking_of(
                RevisionScoped::OtherRevision("aaaaaaaa".to_owned()),
                "bbbbbbbb",
                LexicalCommitState::Settled,
                shipped_weights(),
            )
            .is_none(),
            "rows from another tree are never merged into this answer, and no warning \
             stands in for the recapture"
        );
    }

    #[test]
    fn a_settled_store_holding_no_tree_warns_that_it_will_not_answer() -> TestResult {
        let ranking = super::ranking_of(
            RevisionScoped::NoRevision,
            "bbbbbbbb",
            LexicalCommitState::Settled,
            shipped_weights(),
        )
        .ok_or("a store holding no tree still ranks, by identifier matching alone")?;
        assert!(!ranking.lexical_commit_pending);
        assert!(ranks_by_identifier_alone(&ranking));
        let detail = unavailable_detail(&ranking).ok_or("the tier warns")?;
        assert!(detail.contains("holds no indexed tree"), "{detail}");
        assert!(detail.contains("bbbbbbbb"), "{detail}");
        assert_eq!(ranking.warnings.len(), 1, "exactly one warning is raised");
        Ok(())
    }

    #[test]
    fn a_store_the_lane_is_still_committing_into_warns_naming_the_revision() -> TestResult {
        for searched in [
            RevisionScoped::NoRevision,
            RevisionScoped::OtherRevision("aaaaaaaa".to_owned()),
        ] {
            let ranking = super::ranking_of(
                searched,
                "bbbbbbbb",
                LexicalCommitState::Committing,
                shipped_weights(),
            )
            .ok_or("a tree still committing ranks by identifier matching alone")?;
            assert!(ranks_by_identifier_alone(&ranking));
            let detail = unavailable_detail(&ranking).ok_or("the tier warns")?;
            assert!(
                detail.contains("still committing tree revision bbbbbbbb"),
                "{detail}"
            );
            assert_eq!(ranking.warnings.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn a_store_owed_a_whole_replace_warns_that_it_missed_a_commit() -> TestResult {
        let ranking = super::ranking_of(
            RevisionScoped::OtherRevision("aaaaaaaa".to_owned()),
            "bbbbbbbb",
            LexicalCommitState::Owed {
                cause: "field units_max, observed 1101, maximum 1000".to_owned(),
            },
            shipped_weights(),
        )
        .ok_or("a store that missed a commit ranks by identifier matching alone")?;
        assert!(!ranking.lexical_commit_pending);
        let detail = unavailable_detail(&ranking).ok_or("the tier warns")?;
        assert!(detail.contains("missed a commit"), "{detail}");
        assert!(detail.contains("tree revision bbbbbbbb"), "{detail}");
        assert!(
            detail.ends_with("field units_max, observed 1101, maximum 1000"),
            "the warning carries the refusal the store rendered: {detail}"
        );
        Ok(())
    }

    #[test]
    fn a_matched_store_ranks_its_units_under_the_configured_shares() -> TestResult {
        let ranking = super::ranking_of(
            RevisionScoped::Matched(phased()),
            "bbbbbbbb",
            LexicalCommitState::Committing,
            shipped_weights(),
        )
        .ok_or("a matched store ranks")?;
        assert!(ranks_by_identifier_alone(&ranking));
        assert_eq!(
            ranking.answer.weights(),
            shipped_weights(),
            "a matched store fuses under the shares [search.ranking] set"
        );
        assert_eq!(
            ranking.warnings,
            Vec::new(),
            "a matched store's rows answer whatever the lane still holds"
        );
        Ok(())
    }

    #[test]
    fn a_matched_store_cut_at_its_bound_carries_the_truncation_warning() -> TestResult {
        let ranking = super::ranking_of(
            RevisionScoped::Matched(super::PhasedRanking {
                lexical_truncated_at: Some(1_000),
                ..phased()
            }),
            "bbbbbbbb",
            LexicalCommitState::Settled,
            shipped_weights(),
        )
        .ok_or("a matched store ranks")?;
        let warnings = serde_json::to_value(&ranking.warnings)?;
        assert_eq!(warnings[0]["code"], json!("lexical_ranking_truncated"));
        assert_eq!(warnings[0]["matches_max"], json!(1_000));
        assert_eq!(warnings[1], json!(null), "exactly one warning is raised");
        Ok(())
    }

    #[tokio::test]
    async fn a_search_over_a_tree_the_store_never_held_asks_for_a_recapture() -> TestResult {
        let (_directory, server) = fixture().await?;
        // The store holds the served workspace's tree once the first pass has landed.
        search_after_population(&server, "beacon").await?;
        // A snapshot of an unrelated workspace stands in for a superseded publication: its
        // tree revision is one the server's store was never populated for. Nothing writes
        // into the served workspace, so no rebuild can close the window mid-test.
        let other = tempfile::tempdir()?;
        fs::write(other.path().join("lib.rs"), "pub fn lantern() {}\n")?;
        let moved = stable_candidate(other.path(), 0)?;
        let params: SearchParams = serde_json::from_value(json!({"query": "lantern"}))?;
        assert!(
            server.ranking(&params, &moved).await?.is_none(),
            "a store that never held this tree ends the attempt rather than ranking"
        );
        Ok(())
    }

    #[test]
    fn a_pending_store_warns_lexical_ranking_unavailable_and_keeps_the_shares() -> TestResult {
        let configured = super::ranking_weights(&shipped_search_configuration());
        let ranking =
            super::SearchRanking::unavailable("the lexical commit is pending", configured);
        let warnings = serde_json::to_value(&ranking.warnings)?;
        assert_eq!(warnings[0]["code"], json!("lexical_ranking_unavailable"));
        assert_eq!(
            warnings[0]["detail"],
            json!("the lexical commit is pending")
        );
        // The shares stay what `[search.ranking]` states: fusion normalizes them over
        // the inputs that answered, so an absent store takes nothing from the rest.
        assert!(
            ranking
                .answer
                .weights()
                .share(rift_ranking::RankingInputKind::Lexical)
                > 0.0,
            "the operator's full-text share survives an absent store"
        );
        Ok(())
    }

    #[tokio::test]
    async fn server_refuses_an_unopenable_repository_index() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        super::hermetic_workspace(&root, "")?;
        let index = rift_index::WorkspaceContentCache::repository_database_path(&root)?
            .ok_or("repository index path")?;
        fs::create_dir_all(&index)?;

        let refused = RiftMcp::build(&root, WorkspaceIndexLimits::default())
            .await
            .expect_err("repository index storage must open before serving");

        assert_eq!(refused.slug(), errors::index::database_failed::SLUG);
        assert!(
            refused
                .context()
                .any(|(key, value)| key == "path" && value == index.display().to_string())
        );
        Ok(())
    }

    /// Polls one search-tier pass a test waits on before it gives up: three seconds, at
    /// [`SEARCH_TIER_POLL`] each.
    const SEARCH_TIER_ATTEMPTS_MAX: usize = 60;
    /// Wait between two reads of a search tier still catching up.
    const SEARCH_TIER_POLL: Duration = Duration::from_millis(50);

    /// Whether the search index itself ranked this answer, rather than the revision guard
    /// degrading it to identifier matching while a pass is still pending.
    fn store_ranked(answer: &SearchResult) -> bool {
        !answer.warnings.iter().any(|warning| {
            matches!(
                warning,
                ReadWarning::LexicalRankingUnavailable { .. } | ReadWarning::StaleIndex { .. }
            )
        })
    }

    /// Polls one in-process search until the population lane's pass has landed, and answers
    /// with the first answer the store itself ranked.
    ///
    /// The lane runs every pass off the request path, so neither [`RiftMcp::build`] nor a
    /// landed change hands back an already-populated store. Until the pass lands the
    /// revision guard ranks by identifier matching alone and says so, which is exactly the
    /// condition polled here.
    ///
    /// # Errors
    ///
    /// Returns the warnings the last answer still carried once the bound runs out.
    async fn search_after_population(server: &RiftMcp, query: &str) -> TestResult<SearchResult> {
        let mut answer = run_search(server, query).await?;
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            if store_ranked(&answer) {
                return Ok(answer);
            }
            tokio::time::sleep(SEARCH_TIER_POLL).await;
            answer = run_search(server, query).await?;
        }
        Err(format!(
            "the population lane never stamped the served tree for query {query}; the last \
             answer still carried {:?}",
            answer.warnings
        )
        .into())
    }

    /// Polls `search` at `limit` until the population lane's pass has landed, the same
    /// condition [`search_after_population`] polls for a default-limit request.
    async fn search_at_limit_after_population(
        server: &RiftMcp,
        query: &str,
        limit: u64,
    ) -> TestResult<SearchResult> {
        let params: SearchParams =
            serde_json::from_value(json!({"query": query, "max_results": limit}))
                .expect("test search parameters must deserialize");
        let mut answer = server.answered_search(Parameters(params.clone())).await?.0;
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            if store_ranked(&answer) {
                return Ok(answer);
            }
            tokio::time::sleep(SEARCH_TIER_POLL).await;
            answer = server.answered_search(Parameters(params.clone())).await?.0;
        }
        Err(format!(
            "the population lane never stamped the served tree for query {query} at limit \
             {limit}; the last answer still carried {:?}",
            answer.warnings
        )
        .into())
    }

    /// Three text files for the query-phase cases: one carrying both terms, one carrying
    /// each on its own. Every word is a plain lowercase token, so the query is not
    /// identifier-shaped and no token splits into words - the identifier ranking extracts
    /// no candidate and the store's full-text ranking alone decides the order.
    async fn phased_workspace() -> TestResult<(tempfile::TempDir, RiftMcp)> {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("both.md"),
            "The harbor lighthouse guides every ship home.\n",
        )?;
        fs::write(
            directory.path().join("harbor.md"),
            "The harbor fills with fog before dawn.\n",
        )?;
        fs::write(
            directory.path().join("lighthouse.md"),
            "The lighthouse keeper trims the lamp.\n",
        )?;
        super::hermetic_workspace(directory.path(), "")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        Ok((directory, server))
    }

    /// A multi-term query the precise phase answers: the document carrying every term is
    /// placed first, and the widened phase appends the single-term documents behind it
    /// rather than displacing it.
    #[tokio::test]
    async fn search_places_the_precise_phase_ahead_of_the_widened_one() -> TestResult {
        let (_directory, server) = phased_workspace().await?;
        let answer =
            serde_json::to_value(search_after_population(&server, "harbor lighthouse").await?)?;
        let paths = hit_paths(&answer);
        assert_eq!(
            paths.first(),
            Some(&"both.md"),
            "the document carrying every term is placed first: {answer:#}"
        );
        assert!(
            paths.contains(&"harbor.md") && paths.contains(&"lighthouse.md"),
            "the widened phase appends the single-term documents: {answer:#}"
        );
        Ok(())
    }

    /// A multi-term query no document answers in full: the precise phase places nothing,
    /// and the widened phase answers with the documents carrying one term each.
    #[tokio::test]
    async fn search_answers_through_the_widened_phase_what_the_precise_one_cannot() -> TestResult {
        let (_directory, server) = phased_workspace().await?;
        let answer = serde_json::to_value(search_after_population(&server, "harbor lamp").await?)?;
        let paths = hit_paths(&answer);
        assert!(
            paths.contains(&"harbor.md") && paths.contains(&"lighthouse.md"),
            "no document carries both terms, so only the widened phase can answer: \
             {answer:#}"
        );
        Ok(())
    }

    /// A quoted phrase stays one phrase: it matches where the words sit together and
    /// nowhere else, and it widens into nothing, so the document holding the two words
    /// apart never reaches the answer.
    #[tokio::test]
    async fn a_quoted_phrase_matches_only_where_its_words_sit_together() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("adjacent.md"),
            "The harbor lighthouse guides every ship home.\n",
        )?;
        fs::write(
            directory.path().join("apart.md"),
            "The harbor is far from the lighthouse.\n",
        )?;
        super::hermetic_workspace(directory.path(), "")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;

        let answer =
            serde_json::to_value(search_after_population(&server, "\"harbor lighthouse\"").await?)?;
        let paths = hit_paths(&answer);
        assert!(
            paths.contains(&"adjacent.md"),
            "the phrase matches where its words sit together: {answer:#}"
        );
        assert!(
            !paths.contains(&"apart.md"),
            "a quoted phrase never splits into its own terms: {answer:#}"
        );
        Ok(())
    }

    /// The lexical store ranks at most `matches_max` units for one request. A workspace
    /// whose matches exceed that bound carries the cut as a warning naming the bound; the
    /// same workspace answers a query under the bound with no such warning.
    #[tokio::test]
    async fn search_past_the_lexical_bound_carries_the_truncation_warning() -> TestResult {
        let directory = tempfile::tempdir()?;
        let matches_max = rift_index::LexicalIndexLimits::default().matches_max();
        for index in 0..=matches_max {
            let beacon = directory.path().join(format!("beacon_{index}.rs"));
            fs::write(beacon, "pub fn beacon() {}\n")?;
        }
        fs::write(directory.path().join("lantern.rs"), "pub fn lantern() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;

        let cut = search_after_population(&server, "beacon").await?;
        assert!(
            cut.warnings
                .contains(&ReadWarning::LexicalRankingTruncated {
                    matches_max: u64::from(matches_max),
                }),
            "one match past the bound must carry the cut: {:?}",
            cut.warnings
        );

        let whole = search_after_population(&server, "lantern").await?;
        assert!(
            !whole
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::LexicalRankingTruncated { .. })),
            "a ranking under the bound is not cut: {:?}",
            whole.warnings
        );
        Ok(())
    }

    /// One `:paths` selection of the lexical bound case, with the rows it may answer.
    struct LexicalCase<'case> {
        terms: &'case str,
        selector: &'case str,
        selected: fn(&str) -> bool,
        rows: Option<usize>,
    }

    #[tokio::test]
    async fn literal_search_paths_bound_lexical_matches_before_graph_evaluation() -> TestResult {
        use rift_protocol::query::{QueryLanguage, QueryParams};

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::create_dir(root.join("src"))?;
        for (path, source) in [
            ("src/focus.rs", "pub fn beacon_focus() {}\n"),
            ("witness.rs", "pub fn beacon_root() {}\n"),
            ("src/witness.rs", "pub fn beacon_nested() {}\n"),
            (
                "src/crowded.rs",
                "pub fn beacon_one() {}\npub fn beacon_two() {}\npub fn beacon_three() {}\n",
            ),
        ] {
            fs::write(root.join(path), source)?;
        }
        super::hermetic_workspace(root, "[search.lexical]\nmax_matches = 2\n")?;
        let server = RiftMcp::build_settled(root, WorkspaceIndexLimits::default()).await?;
        search_after_population(&server, "beacon").await?;

        let query = |terms: &str, selector: &str| {
            server.search_query(Parameters(QueryParams {
                include: rift_protocol::query::QueryInclude::default(),
                language: QueryLanguage::Sparql,
                page: 1, max_results: 10, revision: None,
                query: format!(
                    "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
                     SELECT ?path {{ SERVICE :search {{ ?hit :query '{terms}'; :target 'symbol'; {selector} :path ?path }} }}"
                ),
            }))
        };
        for (selector, path) in [
            (
                r#":paths '{"include":["src/focus.rs"]}'^^rdf:JSON;"#,
                "src/focus.rs",
            ),
            (
                r#":paths '{"include":["witness.rs"],"exclude":["*/**"]}'^^rdf:JSON;"#,
                "witness.rs",
            ),
        ] {
            let answer = serde_json::to_value(query("beacon", selector).await?.0)?;
            let rows = answer["answer"]["bindings"]
                .as_array()
                .ok_or_else(|| format!("complete bindings expected: {answer}"))?;
            assert_eq!(rows.len(), 1, "{answer}");
            assert_eq!(rows[0]["path"]["value"], path, "{answer}");
        }
        // D37 (#713): a lexical ranking cut at `max_matches` is a producer bound, so the
        // graph evaluates over the rows the producer returned and the answer carries no
        // warning for the cut.
        let crowded = r#":paths '{"include":["src/crowded.rs"]}'^^rdf:JSON;"#;
        let cases = [
            LexicalCase {
                terms: "beacon",
                selector: "",
                selected: |_| true,
                rows: Some(6),
            },
            LexicalCase {
                terms: "beacon",
                selector: r#":paths '{"include":["witness.rs"]}'^^rdf:JSON;"#,
                selected: |path| path.ends_with("witness.rs"),
                rows: None,
            },
            LexicalCase {
                terms: "beacon",
                selector: crowded,
                selected: |path| path == "src/crowded.rs",
                rows: Some(3),
            },
            LexicalCase {
                terms: "beacon lantern",
                selector: crowded,
                selected: |path| path == "src/crowded.rs",
                rows: None,
            },
        ];
        for LexicalCase {
            terms,
            selector,
            selected,
            rows: rows_expected,
        } in cases
        {
            let answer = serde_json::to_value(query(terms, selector).await?.0)?;
            assert_ne!(answer["outcome"], "unavailable", "{answer}");
            assert!(
                answer["warnings"]
                    .as_array()
                    .is_none_or(|warnings| !warnings
                        .iter()
                        .any(|warning| warning["code"] == "lexical_ranking_truncated")),
                "{answer}"
            );
            let rows = answer["answer"]["bindings"]
                .as_array()
                .ok_or_else(|| format!("bindings expected: {answer}"))?;
            assert!(!rows.is_empty(), "{answer}");
            assert!(
                rows.iter()
                    .all(|row| row["path"]["value"].as_str().is_some_and(selected)),
                "{answer}"
            );
            if let Some(expected) = rows_expected {
                assert_eq!(rows.len(), expected, "{answer}");
            }
        }
        Ok(())
    }

    /// `fetch_limit` reads `results_max` whatever the requested `limit`, so `pages`
    /// reflects the same candidate pool whatever page size the caller asks for: a `limit: 1` request
    /// reports as many pages as the pool a `limit` wide enough to fit it all serves on one
    /// page.
    #[tokio::test]
    async fn search_pages_reflects_the_pool_whatever_the_requested_limit() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn helper_one() {}\npub fn helper_two() {}\npub fn helper_three() {}\n\
             pub fn helper_four() {}\npub fn helper_five() {}\n",
        )?;
        super::hermetic_workspace(directory.path(), "")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;

        let wide = Box::pin(search_at_limit_after_population(&server, "helper", 50)).await?;
        let pool_size = wide.results.len();
        assert!(
            pool_size >= 5,
            "the fixture must rank every declared helper: {wide:#?}"
        );

        let narrow = Box::pin(search_at_limit_after_population(&server, "helper", 1)).await?;
        assert_eq!(
            usize::try_from(narrow.pagination.pages).unwrap_or(usize::MAX),
            pool_size,
            "a limit of 1 must report as many pages as the pool a limit of 50 served on one \
             page: narrow={narrow:#?} wide={wide:#?}"
        );
        Ok(())
    }

    /// Calls `search` through the wire until one hit carries `path`.
    ///
    /// The population lane runs the pass off the request path, so a text file is searchable
    /// only once the pass its publication asked for has landed; identifier matching alone
    /// never reaches a non-source file.
    ///
    /// # Errors
    ///
    /// Returns the last answer that still missed `path` once the bound runs out.
    async fn search_until_hit(
        peer: &rmcp::service::Peer<rmcp::service::RoleClient>,
        query: &str,
        path: &str,
    ) -> TestResult<serde_json::Value> {
        let mut last_answer = json!(null);
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            let answer = peer
                .call_tool(
                    CallToolRequestParams::new("search_retrieval")
                        .with_arguments(arguments(&json!({"query": query}))?),
                )
                .await?;
            let structured = answer
                .structured_content
                .ok_or("search must return structured content")?;
            if structured["results"]
                .as_array()
                .is_some_and(|results| results.iter().any(|hit| hit["path"] == json!(path)))
            {
                return Ok(structured);
            }
            last_answer = structured;
            tokio::time::sleep(SEARCH_TIER_POLL).await;
        }
        Err(format!(
            "the population lane never ranked {path} for query {query}; the last answer was \
             {last_answer:#}"
        )
        .into())
    }

    #[tokio::test]
    async fn startup_populates_the_index_at_the_published_revision() -> TestResult {
        let (directory, server) = fixture().await?;
        let index = Arc::clone(&server.search_index);
        let expected = crate::index_management::IndexCounts::capture(
            &server.published.read().await.current.reads,
        );
        let root = directory.path();
        // The lexical write and its counts finish after the publication is handed over.
        let mut counts = None;
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            counts = crate::index_management::info(root)?
                .workspaces
                .remove(0)
                .counts;
            if counts.as_ref() == Some(&expected) {
                break;
            }
            tokio::time::sleep(SEARCH_TIER_POLL).await;
        }
        assert_eq!(counts, Some(expected.clone()));
        assert_eq!(index.tree_revision().await?, Some(expected.revision));
        Ok(())
    }

    #[tokio::test]
    async fn search_answers_matching_content_while_publication_is_stalled() -> TestResult {
        let (_directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        // Search validates its publication by content, as every read does.
        server
            .validation
            .observed_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let answer = tokio::time::timeout(UNWAITED_READ_MAX, run_search(server, "beacon"))
            .await
            .map_err(|_| "matching content must answer without a publication")??;
        assert!(!answer.results.is_empty(), "the publication answers");
        assert!(
            stale_index_of(&answer.warnings).is_err(),
            "matching content must not warn stale: {:?}",
            answer.warnings
        );
        Ok(())
    }
}
