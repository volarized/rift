pub(crate) mod candidates;
mod commit_reads;
pub(crate) mod comparisons;
pub(crate) mod maintenance;
mod request_plan;
mod source;
use commit_reads::CommitSnapshot;
pub(crate) use commit_reads::CommitSnapshots;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rift_core::SourceVisibility;
use rift_error::{RiftError, errors};
use rift_index::{
    ChangeSet, LastCapture, LexicalIndexLimits, PathChange, PathChanges, TreeCapture,
    WorkspaceIndexLimits, is_connection_unavailable,
};
use rift_protocol::configuration::{
    LspConfiguration, SEARCH_BUSY_TIMEOUT_MS_MAX, SEARCH_POOL_SLOTS_MAX, SearchConfiguration,
    ServerConfiguration,
};
use rift_protocol::context::PublicationAgreement;
use rift_protocol::error as wire;
use rift_protocol::lock::ProductIdentity;
use rift_protocol::map::LspState;
use rift_protocol::read::{
    ReadWarning, SearchParams, SearchResult, SearchScope, TraversalDirection,
};
use rift_protocol::revision::Revision;
use rift_ranking::{
    BodyTerms, FileRowFrequencies, ParsedQuery, QueryPhase, RankingInput, RankingWeights,
};
use rift_search::{RevisionScoped, SearchIndex, StoreRanking};
use rift_server::{
    CalleeRoots, EnginePool, EngineReferences, LspProcessKey, PatternBounds, ReadService,
    SearchRows, StoreAnswer, resolve_engine_references, uses_engine_references,
};
use rmcp::handler::server::common::reject_cursor;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::{IntoCallToolResult, ToolCallContext};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, Implementation, ListResourceTemplatesResult,
    ListResourcesResult, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::blocking::{CollectionLane, WorkerLanes};
use crate::checkout_watch::{CheckoutWatch, ListenStreams};
use crate::failure::{McpErrorExt as _, McpErrorFailExt as _, WireFailure as _};
use crate::global::{
    GlobalRoute, GlobalState, ReadContext, callee_declarations, captured_package_search,
    merge_patterns, merge_search, package_patterns,
};
use crate::history::{AnalysisGate, HistoryFill, HistoryLane};
use crate::http::IdleTracker;
use crate::identity::BuildCheckout;
use crate::metrics::{
    Ending, INITIALIZE, MCP_SERVER_OPERATION_DURATION, McpRequest, PING, RESOURCE_TEMPLATES_LIST,
    RESOURCES_LIST, RESOURCES_READ, SKILLS_GET, SKILLS_LIST, TOOLS_CALL, TOOLS_LIST,
};
use crate::output::{Json, OutputPolicy, ToolFailure};
use crate::parameters::{ParameterFailure, Parameters, SymbolExamples};
use crate::resource;
use crate::server_settings::ServerSettings;
use crate::storage::WorkspaceStorage;
use crate::validation::{
    CommitPreparer, ConfigurationFileState, ConfigurationState, INDEX_CAPTURE_ATTEMPTS_MAX,
    INDEX_DEBOUNCE, IndexState, IndexSupervisor, IndexSupervisorContext, IndexValidation,
    LexicalCommitReport, LexicalCommitState, LexicalLane, LexicalWrite, PendingWatcher,
    PopulationLane, PublishedWorkspace, WatchWorkspace, capture_prepared_workspace,
    configuration_file_state, read_published, run_index_supervisor, workspace_watcher,
};

/// The answer to a tool call that ends with `error` before its tool runs. `operation` records
/// the error.
fn refused_call(
    error: RiftError,
    operation: &rift_tracing::Span,
) -> Result<CallToolResponse, ErrorData> {
    operation.record("error.type", error.slug().as_str());
    error
        .mcp()
        .tool_failure(wire::ErrorPhase::Read)
        .into_call_tool_result()
}

/// What a request does while it waits for the global index.
const GLOBAL_READ_STEP: &str = "reading the global index";

/// The error of `operation` whose `step` was not done when `deadline` ended. `ending` ends the
/// sentence.
fn unfinished_read(
    operation: &str,
    step: &str,
    ending: &str,
    deadline: RequestDeadline,
) -> RiftError {
    if deadline.is_spent() {
        let _ = REQUEST_TIME
            .try_with(|time| time.unfinished.set(Some(Unfinished::Step(step.to_owned()))));
    }
    errors::server::read_unavailable()
        .operation(operation)
        .detail(format!(
            "{step} did not finish within {}ms{ending}",
            deadline.waited().as_millis()
        ))
        .error()
}

/// [`unfinished_read`] as the failure of a tool call.
fn deadline_failure(operation: &str, step: &str, deadline: RequestDeadline) -> ToolFailure {
    unfinished_read(operation, step, "", deadline)
        .mcp()
        .tool_failure(wire::ErrorPhase::Read)
}

/// The error of a capture beside a publication whose packages were resolved by a folder or
/// file that has another kind on disk.
fn build_paths_moved() -> RiftError {
    errors::server::read_unavailable()
        .operation("workspace capture")
        .detail("captured build paths changed during validation")
        .error()
}

/// The error of an answer whose tree moved under every one of its reads.
fn moving_tree_error(operation: &str) -> RiftError {
    errors::server::read_unavailable()
        .operation(operation)
        .detail("source or configuration kept changing while the answer was read")
        .error()
}

/// [`moving_tree_error`] as the failure of a tool.
fn moving_tree_failure(operation: &str) -> ToolFailure {
    moving_tree_error(operation)
        .mcp()
        .tool_failure(wire::ErrorPhase::Read)
}

/// Refuses what was read beside a tree that moved meanwhile, and notes it in the running
/// attempt of a query, which then starts over on the newer publication.
fn refuse_moved_tree(operation: &str) -> RiftError {
    // Outside a query there is nothing to note it in.
    let _ = TREE_NOTES.try_with(|notes| notes.moved.store(true, Ordering::Relaxed));
    moving_tree_error(operation)
}

/// Ends the running attempt of a query for installed dependency files that changed under it.
/// The query then starts over. `None` once it did so before, when less than half of its time
/// is left, and outside a query: the read then keeps what it holds.
fn refuse_moved_dependency(operation: &str) -> Option<RiftError> {
    let starts_over = TREE_NOTES
        .try_with(|notes| {
            let in_time = notes
                .reread_until
                .and_then(RequestDeadline::halfway)
                .is_some_and(|end| tokio::time::Instant::now() < end);
            if in_time {
                notes.dependency_moved.store(true, Ordering::Relaxed);
            }
            in_time
        })
        .unwrap_or(false);
    starts_over.then(|| {
        errors::server::read_unavailable()
            .operation(operation)
            .detail("installed files of a dependency changed while the answer was read")
            .error()
    })
}

/// Whether no read of the running attempt logged a changed dependency file yet. Outside a
/// query every read is the first.
fn first_moved_dependency() -> bool {
    TREE_NOTES
        .try_with(|notes| !notes.dependency_logged.swap(true, Ordering::Relaxed))
        .unwrap_or(true)
}

/// What one attempt of a query found out about the files it read.
#[derive(Default)]
struct TreeNotes {
    /// The tree moved away from the publication under a read.
    moved: std::sync::atomic::AtomicBool,
    /// A comparison failed, and its failure is the answer of the attempt.
    failed: std::sync::atomic::AtomicBool,
    /// Installed files of a dependency changed under a read.
    dependency_moved: std::sync::atomic::AtomicBool,
    /// The attempt logged such a change, and goes on.
    dependency_logged: std::sync::atomic::AtomicBool,
    /// The attempt compares the tree once more after its searches.
    compared_later: std::sync::atomic::AtomicBool,
    /// A dependency change ends the attempt in the first half of this time, once per query.
    reread_until: Option<RequestDeadline>,
}

/// Why an attempt of a query ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AttemptEnd {
    /// Its answer or its failure is the one of the query.
    Answered,
    /// The tree moved under it.
    TreeMoved,
    /// Installed files of a dependency changed under it.
    DependencyMoved,
}

/// Whether a comparison already ended the running attempt of a query.
fn tree_ended_attempt() -> bool {
    TREE_NOTES
        .try_with(|notes| {
            notes.moved.load(Ordering::Relaxed)
                || notes.failed.load(Ordering::Relaxed)
                || notes.dependency_moved.load(Ordering::Relaxed)
        })
        .unwrap_or(false)
}

/// Notes that the running attempt of a query compares the tree with its publication once more
/// after its searches, and starts over when it moved.
fn note_later_comparison() {
    // Outside a query there is nothing to note it in.
    let _ = TREE_NOTES.try_with(|notes| notes.compared_later.store(true, Ordering::Relaxed));
}

/// Whether a comparison noted by [`note_later_comparison`] follows a read of `read`. A query
/// that waits for the retained revisions may hold no search, so none need follow it.
fn compared_later(read: StoreRead) -> bool {
    matches!(read, StoreRead::Rows | StoreRead::Text)
        && TREE_NOTES
            .try_with(|notes| notes.compared_later.load(Ordering::Relaxed))
            .unwrap_or(false)
}

/// Runs one attempt of a query, and says whether [`refuse_moved_tree`] ended it, or
/// [`refuse_moved_dependency`], which does so until halfway through the tool time.
async fn noting_moved_tree<T>(
    reread_until: Option<RequestDeadline>,
    attempt: impl std::future::Future<Output = T>,
) -> (T, AttemptEnd) {
    let watched = async {
        let answer = attempt.await;
        let end = TREE_NOTES.with(|notes| {
            if notes.moved.load(Ordering::Relaxed) {
                AttemptEnd::TreeMoved
            } else if notes.dependency_moved.load(Ordering::Relaxed) {
                AttemptEnd::DependencyMoved
            } else {
                AttemptEnd::Answered
            }
        });
        (answer, end)
    };
    let notes = TreeNotes {
        reread_until,
        ..TreeNotes::default()
    };
    TREE_NOTES.scope(notes, watched).await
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
    // Acceptance bounds pool_slots to 1..=SEARCH_POOL_SLOTS_MAX and timeouts.database to
    // SEARCH_BUSY_TIMEOUT_MS_MIN..=SEARCH_BUSY_TIMEOUT_MS_MAX, so these clamps only guard the
    // narrowing conversion into the adapter's `u32` fields.
    let pool_slots = u32::try_from(search.pool_slots.min(SEARCH_POOL_SLOTS_MAX))
        .unwrap_or(1)
        .max(1);
    let busy_timeout_ms = u32::try_from(
        search
            .timeouts
            .database
            .milliseconds()
            .min(SEARCH_BUSY_TIMEOUT_MS_MAX),
    )
    .unwrap_or(1_000);
    LexicalIndexLimits::new(
        u32::try_from(search.lexical.max_content.bytes()).unwrap_or(u32::MAX),
        pool_slots,
        busy_timeout_ms,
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
    lanes: &WorkerLanes,
    population: &PopulationLane,
    lexical: &LexicalLane,
) -> IndexSupervisorContext {
    IndexSupervisorContext {
        root: root.to_path_buf(),
        limits,
        published: Arc::clone(published),
        validation: Arc::clone(validation),
        lanes: lanes.clone(),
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

/// The publication and capture of one current-tree request.
#[derive(Clone)]
struct ResolvedWorkspace {
    /// The last complete revision, for a query that needs no project facts during startup.
    opening_revision: Option<Arc<Revision>>,
    /// The exact documentation-only edit accepted at the read gate. A later
    /// comparison must still reject any further configuration or source edit.
    documentation_edit: Option<Arc<ConfigurationFileState>>,
    /// The first text write has staged rows but cannot rank the full tree yet.
    staged_search_rows: bool,
    /// Stores to revalidate if another index lands while the context is pending.
    read: StoreRead,
    published: Arc<PublishedWorkspace>,
    /// Why a Git workspace cannot serve this publication as its current tree. A read that
    /// uses the current tree raises it; a read of committed revisions alone does not.
    current_tree_refusal: Option<Arc<rift_error::RiftError>>,
    /// The request-time capture's time, worker admission included. A traversal checks
    /// the same tree once more after its engine walk, and sizes the time it reserves
    /// for that check from this capture ([`RequestDeadline::walk_end`]).
    capture_elapsed: Duration,
    /// The packages that are installed, read once, by the first step of this request that can
    /// use an earlier answer of a language server.
    installation: Arc<tokio::sync::OnceCell<candidates::Installation>>,
    /// The state of the files the embedded Python engine reads, taken in once, by the first
    /// step of this request that asks a language server or can use an earlier answer of one.
    python_files: Arc<tokio::sync::OnceCell<Option<u64>>>,
}

/// The same file can be missing from the publication and moving in the
/// request's capture. Name it once, in the order used for source warnings.
fn moving_files_warning<'a>(
    current: &'a PublishedWorkspace,
    captured: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    use rift_protocol::read::SOURCE_WARNINGS_MAX;
    let omitted = current
        .reads
        .workspace_index()
        .warnings()
        .iter()
        .filter_map(|warning| {
            if let rift_index::WorkspaceIndexWarning::Rewritten(path) = warning {
                Some(path.as_str())
            } else {
                None
            }
        });
    let paths = omitted.chain(captured).collect::<BTreeSet<_>>();
    if paths.is_empty() {
        return None;
    }
    let rest = paths.len().saturating_sub(SOURCE_WARNINGS_MAX);
    let mut names = paths
        .into_iter()
        .take(SOURCE_WARNINGS_MAX)
        .collect::<Vec<_>>()
        .join(", ");
    if rest != 0 {
        use std::fmt::Write as _;
        let _ = write!(names, " and {rest} more");
    }
    Some(format!(
        "The following files kept changing during the read - {names}. To exclude them, add them to `source.exclude` in `rift.toml`."
    ))
}

fn moving_files_context(
    current: &PublishedWorkspace,
    changes: &PathChanges,
) -> Option<rift_error::ErrorContext> {
    moving_files_warning(
        current,
        changes.rewritten().map(rift_core::ProjectPath::as_str),
    )
    .map(|detail| rift_error::ErrorContext::new("files", detail))
}

impl ResolvedWorkspace {
    /// A publication that answers for the tree as it stands, resolved by a capture that
    /// took `capture_elapsed`.
    fn current(published: Arc<PublishedWorkspace>, capture_elapsed: Duration) -> Self {
        Self {
            published,
            current_tree_refusal: None,
            opening_revision: None,
            staged_search_rows: false,
            read: StoreRead::Unread,
            documentation_edit: None,
            capture_elapsed,
            installation: Arc::default(),
            python_files: Arc::default(),
        }
    }
}

/// What a read must resolve before its next request-time capture.
#[derive(Clone, Copy, Debug)]
enum ReadWait {
    /// The first capture checks content even when observations are ahead.
    Capture,
    /// Changed source waits for publication, or for an index capture superseded after
    /// the read's last capture began.
    Rebuild {
        /// A later event can leave the requested publication behind the watcher.
        requested_epoch: u64,
        /// The latest superseded epoch recorded before that capture began.
        superseded_seen: u64,
    },
    /// Changed configuration waits for acceptance and publication.
    Configuration,
}

impl ReadWait {
    const fn rebuild(superseded_seen: u64, requested_epoch: u64) -> Self {
        Self::Rebuild {
            superseded_seen,
            requested_epoch,
        }
    }
}

/// One read's previous request-time capture, and the rebuild it asked for.
///
/// A later capture that found the same tree and configuration found nothing that
/// capture did not already ask for, so it asks for nothing again and proves no movement.
struct PreviousCapture {
    tree: TreeCapture,
    configuration: ConfigurationFileState,
    /// The observation epoch the capture's rebuild request moved the counter to.
    requested_epoch: u64,
}

/// One request-time tree capture for its reconciliation attempt.
struct ReconciliationCapture {
    tree: TreeCapture,
    configuration: ConfigurationFileState,
    capture_elapsed: Duration,
    /// The latest superseded epoch recorded before the capture began.
    superseded_seen: u64,
}

impl PreviousCapture {
    /// Whether a later capture found the tree and configuration this one did.
    fn matches(&self, tree: &TreeCapture, configuration: &ConfigurationFileState) -> bool {
        self.tree == *tree && self.configuration == *configuration
    }

    /// Whether a later capture is owed this capture's rebuild and nothing more.
    ///
    /// It is when `tree` and `configuration` match this capture and `current` still
    /// predates the rebuild this capture asked for.
    fn awaits_publication(
        &self,
        current: &PublishedWorkspace,
        tree: &TreeCapture,
        configuration: &ConfigurationFileState,
    ) -> bool {
        self.matches(tree, configuration) && current.epoch < self.requested_epoch
    }
}

impl RiftMcp {
    /// `uri` with the worktree it names by `.` or its name, as answers write it, taken to
    /// that worktree's folder, which a read takes.
    async fn address_folder(&self, uri: &str) -> Result<String, ErrorData> {
        if !uri.contains("worktree=") {
            return Ok(uri.to_owned());
        }
        let root = self.root.clone();
        let mut address = serde_json::Value::String(uri.to_owned());
        let address = self
            .lanes
            .read
            .run("resource address", move || {
                crate::context::address_folders(
                    &mut crate::context::ListedCheckouts::default(),
                    &root,
                    &mut address,
                );
                Ok(address)
            })
            .await
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        Ok(address.as_str().unwrap_or(uri).to_owned())
    }

    /// The worktrees of the served repository, when it has several, and the refusal of a
    /// `request` that names none of them or an address of another than its context.
    async fn accepted_worktrees(
        &self,
        request: &mut CallToolRequestParams,
    ) -> Result<(Option<crate::context::AddressWorktrees>, Option<RiftError>), ErrorData> {
        let (root, mut call) = (self.root.clone(), request.clone());
        let (worktrees, refused, arguments) = self
            .lanes
            .read
            .run("accepted worktrees", move || {
                let mut listed = crate::context::ListedCheckouts::default();
                let worktrees = listed.addresses(&root);
                let refused = worktrees.as_ref().and_then(|worktrees| {
                    context_missing(&call, worktrees).or_else(|| {
                        let arguments = call.arguments.as_ref()?;
                        crate::context::accept_addresses(&mut listed, &root, &call.name, arguments)
                            .err()
                    })
                });
                // A read takes the folder of a worktree whose address an answer wrote by name.
                if refused.is_none()
                    && let Some(arguments) = &mut call.arguments
                {
                    for value in arguments.values_mut() {
                        crate::context::address_folders(&mut listed, &root, value);
                    }
                }
                Ok((worktrees, refused, call.arguments))
            })
            .await
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        request.arguments = arguments;
        Ok((worktrees, refused))
    }
}

/// The request-time capture a test forces in place of reading the tree.
#[cfg(test)]
type ForcedTreeCapture = dyn Fn(&PublishedWorkspace) -> Result<(TreeCapture, ConfigurationFileState), RiftError>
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

#[cfg(test)]
tokio::task_local! {
    /// A delayed capture can keep its permits even when its caller stops waiting.
    static DELAYED_CAPTURE_STARTED: Box<dyn Fn() + Send + Sync>;
}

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
        Ok(Box::pin(Self::assemble_settled(
            absolute_root(root)?,
            limits,
            None,
            BuildCheckout::Unversioned,
            workspace_watcher,
            LexicalLane::spawn,
            None,
        ))
        .await?
        .supervised()
        .await
        .with_settled_dependency_context()
        .await)
    }

    /// Finish the fixture's real Python handshake under the configured startup
    /// deadline. No source request runs here. Edge reads keep their own deadline.
    async fn start_fixture_python(&self) -> Result<(), RiftError> {
        let pool = self.engine_pool().await;
        let slot = pool
            .engine_for(&rift_protocol::read::Language {
                name: "python".to_owned(),
                dialect: None,
            })
            .expect("fixture configures Python");
        let startup = Duration::from_millis(slot.configuration().timeouts.start.milliseconds());
        slot.request(
            |_| Box::pin(std::future::ready(Ok(()))),
            tokio::time::Instant::now() + startup,
        )
        .await?;
        assert_eq!(
            pool.state_for_key(slot.process_key()),
            Some(LspState::Ready)
        );
        Ok(())
    }

    /// [`Self::build_settled`] with a watcher on no path: neither an event nor the check its
    /// start owes rebuilds a preparation the fixture installs.
    pub(crate) async fn build_settled_unwatched(
        root: &Path,
        limits: WorkspaceIndexLimits,
    ) -> Result<Self, RiftError> {
        Ok(Box::pin(Self::assemble_settled(
            absolute_root(root)?,
            limits,
            None,
            BuildCheckout::Unversioned,
            crate::validation::unwatched,
            LexicalLane::spawn,
            None,
        ))
        .await?
        .supervised()
        .await
        .with_settled_dependency_context()
        .await)
    }

    /// The fixture once its startup's second publication, the one with the dependency
    /// context known, is the current one; a fixture is not settled before it. The wait ends
    /// with the publication itself: the context reads the toolchain in child processes, whose
    /// time no fixture can bound.
    async fn with_settled_dependency_context(self) -> Self {
        self.known_dependency_context().await;
        self
    }

    /// The current publication once its dependency context is known: the second publication
    /// of a startup, which shares the index of the first. Waits on the publication change
    /// notification.
    pub(crate) async fn known_dependency_context(&self) -> Arc<PublishedWorkspace> {
        loop {
            let changed = self.validation.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let current = Arc::clone(&self.published.read().await.current);
            if current.reads.dependency_context_state()
                != rift_server::DependencyContextState::Pending
            {
                return current;
            }
            changed.await;
        }
    }

    /// Replace the startup map with a ranking too large for one frame.
    pub(crate) async fn install_test_map(&self, map: resource::CachedMap) {
        let mut published = self.published.write().await;
        published.current = Arc::new(published.current.with_test_map(map));
    }

    /// The reads of the current publication.
    pub(crate) async fn published_reads(&self) -> Arc<rift_server::ReadService> {
        Arc::clone(&self.published.read().await.current.reads)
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

    /// Hold a completed build until the test publishes it.
    pub(crate) async fn hold_fixture(&self) -> Result<Arc<PublishedWorkspace>, RiftError> {
        let ready = Arc::clone(&self.published.read().await.current);
        self.publish_preparing_fixture().await?;
        Ok(ready)
    }

    pub(crate) async fn finish_fixture(&self, ready: Arc<PublishedWorkspace>) {
        self.published.write().await.current = ready;
        self.validation.changed.notify_waiters();
    }

    /// Replaces the fixture's complete publication with a new preparation snapshot.
    pub(crate) async fn publish_preparing_fixture(&self) -> Result<(), RiftError> {
        let current = Arc::clone(&self.published.read().await.current);
        let (preparing, _) = crate::validation::empty_workspace_preparation(
            &self.root,
            self.limits,
            current.configuration.clone(),
            current.epoch,
            &self.lanes.content_cache(),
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
        let wait = lane.write_finished(revision, "lexical commit");
        tokio::time::timeout(LEXICAL_COMMIT_MAX, wait)
            .await
            .map_err(|_| {
                crate::index_management::unavailable(
                    "lexical commit",
                    "the lexical write did not land",
                )
            })?
    }

    /// Waits for the current lexical commit and its trigram batches before a fixture reads.
    async fn search_index_ready(&self) -> Result<(), RiftError> {
        const TRIGRAM_WAIT_MAX: Duration = Duration::from_secs(120);
        self.lexical_committed().await?;
        let end = tokio::time::Instant::now() + TRIGRAM_WAIT_MAX;
        loop {
            let landed = self.lexical.landed();
            if self.lexical.trigrams_ready() {
                return Ok(());
            }
            tokio::time::timeout_at(end, landed).await.map_err(|_| {
                crate::index_management::unavailable(
                    "search index",
                    "the trigram index is not ready",
                )
            })?;
        }
    }

    /// Builds a storage-backed fixture after production preparation completes.
    async fn build_settled_with_storage(
        root: &Path,
        limits: WorkspaceIndexLimits,
        storage: WorkspaceStorage,
        checkout: BuildCheckout,
    ) -> Result<Self, RiftError> {
        Ok(Box::pin(Self::assemble_settled(
            absolute_root(root)?,
            limits,
            Some(storage),
            checkout,
            workspace_watcher,
            LexicalLane::spawn,
            None,
        ))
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
            CollectionLane,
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
        ) -> Result<(TreeCapture, ConfigurationFileState), RiftError>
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
        ) -> Result<(TreeCapture, ConfigurationFileState), RiftError>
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

/// The other checkouts one comparison reads the live files of.
#[derive(Default)]
pub(crate) struct OtherCheckouts {
    checkouts: Vec<rift_server::ComparedCheckout>,
    /// Keep the servers of `checkouts` from being released until the comparison ends.
    activities: Vec<crate::repository_http::RepositoryRequestActivity>,
}

/// Whether `error` says that files moved while a capture read them.
fn files_moved(error: &RiftError) -> bool {
    error.slug() == errors::index::workspace_changed_during_capture::SLUG
}

/// Whether a request reads retained history.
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

/// What a request reads beside the published tree, and so waits for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StoreRead {
    /// The published tree alone: it holds its symbols, edges and sources itself.
    Unread,
    /// Code reads can use the current symbols while the documentation selection changes.
    Code,
    /// As [`Self::Code`], with the search rows or the text needed by a symbol search.
    CodeRows,
    CodeText,
    /// The search rows of the published tree.
    Rows,
    /// The file text of the published tree: its search rows, or the text the published tree
    /// holds itself while a write of the whole tree runs or is owed.
    Text,
    /// Commit messages only. The publication supplies configuration and a revision.
    Commits,
    /// The search rows of the published tree, and the retained revisions.
    History,
}

impl StoreRead {
    fn symbols(request: &rift_protocol::mcp_symbol::SymbolsRequest) -> Self {
        if request
            .include
            .contains(&rift_protocol::symbol_read::SymbolSourceInclude::Documentation)
        {
            Self::Unread
        } else {
            Self::Code
        }
    }

    fn code_only(self) -> bool {
        matches!(self, Self::Code | Self::CodeRows | Self::CodeText)
    }

    fn stores(self) -> Self {
        match self {
            Self::Code | Self::Commits => Self::Unread,
            Self::CodeRows => Self::Rows,
            Self::CodeText => Self::Text,
            other => other,
        }
    }

    /// A graph without retrieval reads only code. Otherwise every search
    /// must select symbols to be independent of documentation collection.
    fn searches<'a>(requests: impl IntoIterator<Item = &'a SearchParams>) -> Self {
        let mut requests = requests.into_iter().peekable();
        if requests.peek().is_none() {
            return Self::Code;
        }
        let mut symbols = true;
        let mut patterns = true;
        for request in requests {
            symbols &= request.target == rift_protocol::read::SearchParamsTarget::Symbol;
            patterns &= request.pattern.is_some();
        }
        match (symbols, patterns) {
            (true, true) => Self::CodeText,
            (true, false) => Self::CodeRows,
            (false, true) => Self::Text,
            (false, false) => Self::Rows,
        }
    }
}

/// What the search store answered for both query phases of one request.
#[derive(Debug)]
struct PhasedRanking {
    precise: Vec<RankingInput>,
    broad: Vec<RankingInput>,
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

/// The store ranking one search request merges, with warnings for configured bounds.
/// A store holding another tree asks the request to capture a matched publication.
#[derive(Debug, Default)]
struct SearchRanking {
    answer: StoreAnswer,
    warnings: Vec<ReadWarning>,
}

impl SearchRanking {
    /// No store ranking and no reason to report: the request never consulted the store.
    fn without_store(weights: RankingWeights) -> Self {
        Self::unranked(StoreAnswer::without_store(weights))
    }

    /// `answer` as it stands, with nothing about the store to report.
    const fn unranked(answer: StoreAnswer) -> Self {
        Self {
            answer,
            warnings: Vec::new(),
        }
    }
}

/// A matched store ranks one captured tree; any other stamp asks for another capture.
fn ranking_of(
    searched: RevisionScoped<PhasedRanking>,
    weights: RankingWeights,
) -> Option<SearchRanking> {
    match searched {
        RevisionScoped::Matched(phased) => {
            let answer = StoreAnswer::new(phased.precise, phased.broad, weights)
                .with_file_rows(phased.file_rows);
            Some(SearchRanking {
                answer: match phased.history {
                    Some(history) => answer.with_history(history.0, history.1),
                    None => answer,
                },
                warnings: Vec::new(),
            })
        }
        _ => None,
    }
}

/// The least a walk reserves before the request's deadline, as a share of the request
/// budget: a tenth. Closing the walk's document and building the answer with its warning
/// fit inside it; [`WALK_CAPTURE_RESERVE_FACTOR`] sizes the reserve past it for a tree
/// whose check takes longer.
const WALK_BUDGET_RESERVE_DIVISOR: u32 = 10;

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

/// Evidence for a refusal, replaced on each successful capture.
#[derive(Default)]
struct ReadProgress {
    moving: BTreeSet<String>,
    waiting_for_rows: bool,
}

impl ReadProgress {
    /// Differences between two successful captures are ordinary edits.
    /// Only changes observed within this read justify leaving a file out.
    fn observe_capture(&mut self, current: &PublishedWorkspace, tree: &mut TreeCapture) {
        self.moving = tree
            .changes()
            .rewritten()
            .map(ToString::to_string)
            .collect();
        tree.accept_omissions(current.reads.workspace_index());
    }
}

tokio::task_local! {
    /// The deadline a list read set for every entry it reads, or a graph query for its
    /// searches.
    pub(crate) static LIST_DEADLINE: RequestDeadline;

    /// History snapshots shared by the graph's retrieval services and history projection.
    static GRAPH_HISTORY: Arc<rift_history_store::StoreSnapshots>;

    /// What the reads of one answer share.
    static ANSWER_READS: AnswerReads;

    /// What the running attempt of a query found out about the tree.
    static TREE_NOTES: TreeNotes;

    /// The last snapshot of committed source the answer in progress built, set by
    /// [`one_source_state`].
    static SOURCE_STATE: Arc<tokio::sync::Mutex<Option<HeldSourceState>>>;
}

/// The files Git keeps that `revision` names, of a commit or staged; `None` for the live
/// files, for a release, and for no revision.
fn git_files(revision: Option<&Revision>) -> Option<rift_server::SourceStateSelection> {
    let revision = revision?;
    let cached = *revision == Revision::staged();
    let commit = revision.git_revision();
    (cached || commit.is_some()).then_some(rift_server::SourceStateSelection {
        revision: commit,
        cached,
        submodule: None,
    })
}

/// Only two committed sides can be compared independently of the checkout.
fn two_commits(change: &rift_protocol::change::ChangeSelection) -> bool {
    change.from.revision.is_some() && change.to.revision.is_some()
}

/// A comparison names its own sides. A search can name a commit in its
/// parameters or in the context of a retrieval service.
fn searches_commits(
    params: &SearchParams,
    context: Option<&rift_protocol::context::ReadContext>,
) -> bool {
    if params.target == rift_protocol::read::SearchParamsTarget::Commit {
        return true;
    }
    if let Some(change) = &params.change {
        return two_commits(change);
    }
    if let Some(context) = context {
        return context.revision().is_some() && context.package().is_none();
    }
    params
        .revision
        .as_ref()
        .and_then(Revision::git_revision)
        .is_some()
}

/// The project side of a combined search validates the served tree. A global
/// package release selects the remote owner within that tree's dependency context.
fn project_search_page(params: &SearchParams) -> SearchParams {
    let mut page = params.clone();
    page.page = 1;
    if params.scope == SearchScope::Global
        && matches!(
            params.revision.as_ref().map(Revision::point),
            Some(rift_protocol::revision::RevisionPoint::Release(
                rift_protocol::identity::SymbolNamespace::Package { .. },
                _
            ))
        )
    {
        page.revision = None;
    }
    page
}

/// The snapshot of committed source an answer reads, with the checkout and the state the
/// answer names.
struct HeldSourceState {
    root: PathBuf,
    selection: rift_server::SourceStateSelection,
    snapshot: Arc<CommitSnapshot>,
}

/// Runs `answer` so that its reads of one commit share one snapshot, which goes with it.
async fn one_source_state<T>(answer: impl std::future::Future<Output = T>) -> T {
    SOURCE_STATE.scope(Arc::default(), answer).await
}

#[cfg(test)]
thread_local! {
    /// The snapshots of committed source the tasks of this thread built.
    static SOURCE_STATE_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What a capture found equal to the tree.
struct MatchedTree {
    /// Weak, so an index that is replaced meanwhile is not kept for the wait of a read.
    reads: std::sync::Weak<ReadService>,
    configuration: ConfigurationFileState,
    capture_elapsed: Duration,
}

impl MatchedTree {
    fn of(resolved: &ResolvedWorkspace) -> Self {
        Self {
            reads: Arc::downgrade(&resolved.published.reads),
            configuration: resolved.published.configuration.file_state.clone(),
            capture_elapsed: resolved.capture_elapsed,
        }
    }

    /// Whether `published` serves the index and the configuration of this match.
    fn is_served_by(&self, published: &PublishedWorkspace) -> bool {
        std::ptr::eq(self.reads.as_ptr(), Arc::as_ptr(&published.reads))
            && self.configuration == published.configuration.file_state
    }
}

/// What the reads of one answer share.
#[derive(Default)]
struct AnswerReads {
    targets: candidates::EngineTargetReads,
    /// The publication every read uses, once the first of them resolved it: an edit
    /// published between two of them reaches the next answer, not a part of this one.
    publication: std::sync::OnceLock<ResolvedWorkspace>,
    /// Whether a language engine was asked. It reads the files of the tree, which can move
    /// away from the publication.
    asked_engine: std::sync::atomic::AtomicBool,
    /// A context wait saw a new tree. Recompute any edges already read.
    replaced: std::sync::atomic::AtomicBool,
}

/// The time for a complete answer once all its indexes are ready.
#[derive(Clone, Copy)]
pub(crate) struct ToolTime {
    name: &'static str,
    budget: Duration,
}

impl ToolTime {
    pub(crate) fn new(name: &'static str, budget: Duration) -> Self {
        Self { name, budget }
    }

    fn failure(self) -> RiftError {
        let step = REQUEST_TIME
            .try_with(|time| time.unfinished.take())
            .ok()
            .flatten();
        let limit = format!(
            "{}ms (`server.timeouts.{}`)",
            self.budget.as_millis(),
            self.name
        );
        let detail = match step {
            Some(Unfinished::Dependencies(reads)) => format!(
                "Rift is still reading the dependency context after {limit}. {} Retry when package discovery finishes.",
                reads.version_command_status()
            ),
            Some(Unfinished::Step(step)) => format!("{step} did not finish within {limit}"),
            Some(Unfinished::History) => format!("the history fill did not finish within {limit}"),
            None => format!("{} did not finish within {limit}", self.name),
        };
        errors::server::read_unavailable()
            .operation(self.name)
            .detail(detail)
            .error()
    }

    /// Includes worker admission and rendering. A last poll that runs past the
    /// deadline can return a value even though the timer has expired.
    async fn finish<T>(
        self,
        deadline: RequestDeadline,
        answer: impl Future<Output = T>,
    ) -> Result<T, RiftError> {
        match tokio::time::timeout_at(deadline.at, answer).await {
            Ok(value) if !deadline.is_spent() => Ok(value),
            _ => Err(self.failure()),
        }
    }

    /// A combined answer starts here after its producers have answered, each
    /// under the time of its own project.
    pub(crate) async fn after_producers<T, F: Future<Output = T>>(
        self,
        answer: impl FnOnce(std::time::Instant) -> F,
    ) -> Result<T, RiftError> {
        let deadline = RequestDeadline::starting(self.budget);
        self.finish(deadline, answer(deadline.at.into_std())).await
    }
}

enum Unfinished {
    Step(String),
    /// Look up the active commands when the timer expires.
    Dependencies(Arc<rift_server::ReadService>),
    History,
}

/// A request waits for the index from arrival. One tool deadline then covers
/// all retries, list entries and graph searches.
struct RequestTime {
    index: RequestDeadline,
    /// The worktree a comparison is opening when the index timer fires.
    opening: std::cell::Cell<Option<PathBuf>>,
    /// The Git snapshot whose progress the index timeout should report.
    preparing: std::cell::Cell<Option<Arc<CommitSnapshot>>>,
    tool: ToolTime,
    ready: tokio::sync::watch::Sender<Option<RequestDeadline>>,
    unfinished: std::cell::Cell<Option<Unfinished>>,
    #[cfg(test)]
    workers: Option<WorkerLanes>,
    #[cfg(test)]
    held: std::cell::OnceCell<[tokio::sync::OwnedSemaphorePermit; 2]>,
}

tokio::task_local! {
    static REQUEST_TIME: RequestTime;
}

impl RequestTime {
    fn start_tool(&self) {
        self.ready.send_if_modified(|started| {
            if started.is_some() || tokio::time::Instant::now() >= self.index.at {
                return false;
            }
            #[cfg(test)]
            if let Some(workers) = &self.workers {
                self.held.get_or_init(|| workers.hold_tool_workers());
            }
            *started = Some(RequestDeadline::starting(self.tool.budget));
            true
        });
    }
}

impl RiftMcp {
    async fn timed_request<T>(
        &self,
        arrived: tokio::time::Instant,
        operation: &str,
        answer: impl Future<Output = T>,
    ) -> Result<T, ToolFailure> {
        let times = match self.validation.server_settings() {
            Some(settings) => settings.current().timeouts,
            None => self.server_configuration().await.timeouts,
        };
        let Some((tool, time)) = times.tool(operation) else {
            return Ok(answer.await);
        };
        let budget = Duration::from_millis(times.index.milliseconds());
        let index = RequestDeadline {
            at: arrived + budget,
            budget,
        };
        let (ready, mut started) = tokio::sync::watch::channel(None);
        let limit = ToolTime::new(tool, Duration::from_millis(time.milliseconds()));
        let time = RequestTime {
            index,
            opening: std::cell::Cell::new(None),
            preparing: std::cell::Cell::new(None),
            tool: limit,
            ready,
            unfinished: std::cell::Cell::new(None),
            #[cfg(test)]
            workers: self.hold_tool_workers.then(|| self.lanes.clone()),
            #[cfg(test)]
            held: std::cell::OnceCell::new(),
        };
        REQUEST_TIME
            .scope(time, async {
                let mut answer = std::pin::pin!(LIST_DEADLINE.scope(index, answer));
                let completed = tokio::select! {
                    biased;
                    result = &mut answer => Some(result),
                    _ = started.changed() => None,
                    () = tokio::time::sleep_until(index.at) => None,
                };
                let deadline = *started.borrow();
                let error = if let Some(deadline) = deadline {
                    // The poll that made the last index ready may also have
                    // completed the answer. Never poll a completed future again.
                    let rest = async {
                        match completed {
                            Some(result) => result,
                            None => answer.await,
                        }
                    };
                    return limit
                        .finish(deadline, rest)
                        .await
                        .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read));
                } else if let Some(result) = completed
                    && !index.is_spent()
                {
                    return Ok(result);
                } else {
                    let progress = match REQUEST_TIME
                        .with(|time| (time.opening.take(), time.unfinished.take()))
                    {
                        (Some(root), _) => index.worktree_opening(&root),
                        (None, Some(Unfinished::History)) => {
                            self.history_readiness_stall(index.budget).await
                        }
                        (None, _) => self.readiness_stall(index.budget, None).await,
                    };
                    errors::server::read_unavailable()
                        .operation(tool)
                        .detail(format!("{progress} (`server.timeouts.index`)"))
                        .error()
                };
                Err(error.mcp().tool_failure(wire::ErrorPhase::Read))
            })
            .await
    }
}

/// The end of one phase of a request and the time it was given.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RequestDeadline {
    at: tokio::time::Instant,
    budget: Duration,
}

impl RequestDeadline {
    /// The deadline a request entering now gets from `budget`.
    pub(crate) fn starting(budget: Duration) -> Self {
        Self {
            at: tokio::time::Instant::now() + budget,
            budget,
        }
    }

    /// The deadline taken before the repository opened this request's workspace.
    fn from_http(extensions: &rmcp::model::Extensions) -> Option<Self> {
        extensions
            .get::<axum::http::request::Parts>()?
            .extensions
            .get::<Self>()
            .copied()
    }

    /// A read may take a copy before the publication arrives. Resolve that copy
    /// again after the wait, leaving shorter deadlines of individual steps alone.
    fn current(self) -> Self {
        REQUEST_TIME
            .try_with(|time| {
                if self.at == time.index.at {
                    time.ready.borrow().unwrap_or(self)
                } else {
                    self
                }
            })
            .unwrap_or(self)
    }

    pub(crate) fn at(self) -> tokio::time::Instant {
        self.current().at
    }

    fn halfway(self) -> Option<tokio::time::Instant> {
        self.at().checked_sub(self.budget() / 2)
    }

    fn budget(self) -> Duration {
        self.current().budget
    }

    fn waited(self) -> Duration {
        self.budget().saturating_sub(self.remaining())
    }

    fn worktree_opening(self, root: &Path) -> String {
        format!(
            "the worktree {} is still being opened after {}ms; resend the request once it is",
            root.display(),
            self.waited().as_millis()
        )
    }

    /// The time of day the request entered at.
    fn asked(self) -> std::time::SystemTime {
        let now = std::time::SystemTime::now();
        now.checked_sub(self.waited()).unwrap_or(now)
    }

    /// What is left of the budget for readiness waits, zero once it is spent.
    fn remaining(self) -> Duration {
        self.at()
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
        let floor = self.budget() / WALK_BUDGET_RESERVE_DIVISOR;
        let check = capture_elapsed.saturating_mul(WALK_CAPTURE_RESERVE_FACTOR);
        self.at() - floor.max(check).min(self.budget())
    }

    /// The last instant for accepting engine answers, including their tree check.
    fn graph_check_end(self) -> tokio::time::Instant {
        self.at() - self.budget() / WALK_BUDGET_RESERVE_DIVISOR
    }

    /// Ends graph engine waits before their cleanup, tree revalidation, and graph evaluation
    /// spend the rest of the same request budget.
    fn graph_walk_end(self, capture_elapsed: Duration) -> tokio::time::Instant {
        let evaluation = self.budget() / WALK_BUDGET_RESERVE_DIVISOR;
        let revalidation = capture_elapsed.saturating_mul(WALK_CAPTURE_RESERVE_FACTOR);
        let reserve = ENGINE_READ_GRACE
            .saturating_add(revalidation)
            .saturating_add(evaluation);
        self.at() - reserve.min(self.budget())
    }
}

/// Why one read of the full-text store produced no ranking.
#[derive(Debug)]
enum StoreReadFailure {
    /// The workspace database handed the read no pooled connection within
    /// `search.timeouts.database`, so the request waits for the store within its read deadline.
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
                "the full-text store got no pooled connection"
            );
            return Self::ConnectionUnavailable;
        }
        Self::Refused(error.mcp().tool_failure(wire::ErrorPhase::Read))
    }
}

/// Proves the path matcher can select at most one physical path.
fn exact_search_path(params: &SearchParams) -> Option<rift_core::ProjectPath> {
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
    std::fs::write(root.join("rift.toml"), contents)?;
    global_api::configure_empty(root)
}

/// The established FQDN of the best declaration matching `name` in `reads`.
///
/// # Errors
///
/// Returns the index failure, or a message when no declaration with an identity matches.
#[cfg(test)]
pub(crate) fn declared_fqdn(
    reads: &rift_server::ReadService,
    name: &str,
) -> Result<rift_protocol::identity::SymbolAddress, String> {
    let index = reads.workspace_index();
    let matches = index.symbols(name).map_err(|error| error.to_string())?;
    for matched in matches {
        let assembled = index
            .assembled_symbol(matched)
            .map_err(|error| error.to_string())?;
        if let Some(identity) = assembled.identity() {
            return Ok(identity.clone());
        }
    }
    Err(format!("no declared identity for {name}"))
}

/// One request capture's files and the watcher position that selected them.
#[derive(Debug, Default)]
struct RequestCapture {
    files: Arc<LastCapture>,
    selection: Option<(u64, ConfigurationFileState)>,
}

impl RequestCapture {
    /// A concurrent capture may already have advanced the shared selection.
    fn replace_if_current(
        &mut self,
        last: &Arc<LastCapture>,
        next: LastCapture,
        epoch: u64,
        configuration: ConfigurationFileState,
    ) {
        if Arc::ptr_eq(last, &self.files) {
            self.files = Arc::new(next);
            self.selection = Some((epoch, configuration));
        }
    }

    /// Move the initial selection into the shared slot before any reader
    /// waits for capacity. A cancelled request cannot take it away.
    fn start(&mut self, current: &PublishedWorkspace) {
        if let Some((epoch, files)) = current.take_prepared_read_capture()
            && self.selection.is_none()
        {
            self.files = files;
            self.selection = Some((epoch, current.configuration.file_state.clone()));
        }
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
    source_root: PathBuf,
    identity: ProductIdentity,
    limits: WorkspaceIndexLimits,
    published: Arc<RwLock<IndexState>>,
    /// Index states held by this repository process.
    peers: Option<crate::peers::PeerIndexes>,
    repository: Arc<
        std::sync::OnceLock<std::sync::Weak<crate::repository_http::RepositoryWorkspaceRegistry>>,
    >,
    validation: Arc<IndexValidation>,
    /// Cancels the index supervisor when the last clone drops. The
    /// supervisor task and the watcher hold [`IndexValidation`] directly,
    /// never this guard, so the guard's drop is what ends them.
    #[expect(dead_code, reason = "held for its cancel-on-last-drop effect")]
    supervisor_cancellation: Arc<tokio_util::sync::DropGuard>,
    lanes: WorkerLanes,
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
    /// The last request-time capture's stats and file keys: the next capture reads only the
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
    #[cfg(test)]
    pub(crate) waiting_for_preparation: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    hold_tool_workers: bool,
    tool_router: ToolRouter<Self>,
    local_views: Arc<std::sync::OnceLock<rift_server::LocalSymbolViews>>,
    retrieval_views: Arc<rift_server::LocalSymbolViews>,
    commit_snapshots: Arc<CommitSnapshots>,
    candidate_responses: Arc<candidates::CandidateResponses>,
    /// Analyses of installed package files, kept between questions.
    installed_analyses: Arc<candidates::KeptAnalyses>,
    /// The index supervisor's parts while no request has needed the index yet.
    deferred_supervisor: Arc<DeferredSupervisor>,
    /// The `subscriptions/listen` streams of this worktree, and the checkout count they and
    /// the tool list read.
    streams: ListenStreams,
}

/// The parts of an index supervisor a served workspace starts on its first request that
/// needs the index: until then, the workspace collects no file.
#[derive(Default)]
struct DeferredSupervisor(std::sync::Mutex<Option<SupervisorParts>>);

impl std::fmt::Debug for DeferredSupervisor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeferredSupervisor")
            .field("deferred", &self.held().is_some())
            .finish()
    }
}

impl DeferredSupervisor {
    fn held(&self) -> std::sync::MutexGuard<'_, Option<SupervisorParts>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The watcher, the invalidations it feeds, the supervisor's context, and the history
/// fill that starts with the supervisor.
struct SupervisorParts {
    watcher: PendingWatcher,
    invalidations: tokio::sync::mpsc::Receiver<()>,
    context: IndexSupervisorContext,
    history_fill: Option<HistoryFill>,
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
    lanes: Option<WorkerLanes>,
    /// A one-shot sync uses the same acceptance as its concurrent history pass.
    sync_configuration: Option<Box<ConfigurationState>>,
    /// The other checkouts of the repository the serving process serves.
    peers: Option<crate::peers::PeerIndexes>,
}

type AssemblyViews = (
    Arc<std::sync::OnceLock<rift_server::LocalSymbolViews>>,
    Arc<rift_server::LocalSymbolViews>,
);

struct AssemblyPublication {
    root: PathBuf,
    limits: WorkspaceIndexLimits,
    identity: ProductIdentity,
    startup_configuration: Box<ConfigurationState>,
    lanes: WorkerLanes,
    validation: Arc<IndexValidation>,
    published: Arc<PublishedWorkspace>,
    search: SearchTier,
    activity: Arc<IdleTracker>,
    history: Option<HistoryLane>,
    peers: Option<crate::peers::PeerIndexes>,
    one_shot: bool,
    watcher: PendingWatcher,
    invalidations: tokio::sync::mpsc::Receiver<()>,
    history_fill: Option<HistoryFill>,
}

/// One server built and not yet supervised: the watcher, the invalidations it feeds, and
/// the supervisor's context, held apart from the server until [`Self::supervised`] starts
/// the task that consumes them.
struct AssembledServer {
    server: RiftMcp,
    watcher: PendingWatcher,
    invalidations: tokio::sync::mpsc::Receiver<()>,
    context: IndexSupervisorContext,
    history_fill: Option<HistoryFill>,
}

impl AssembledServer {
    /// Starts the index supervisor over the held parts and returns the serving server.
    async fn supervised(self) -> RiftMcp {
        let server = self.deferred();
        server.start_supervisor(false).await;
        server
    }

    /// Returns the serving server holding the supervisor's parts: its first request that
    /// needs the index starts the supervisor, see [`RiftMcp::supervise`].
    fn deferred(mut self) -> RiftMcp {
        if let Some(fill) = &mut self.history_fill {
            fill.after_first_write(crate::validation::FirstIndex {
                published: Arc::clone(&self.server.published),
                changed: Arc::clone(&self.server.validation.changed),
                lexical: self.server.lexical.clone(),
            });
        }
        *self.server.deferred_supervisor.held() = Some(SupervisorParts {
            watcher: self.watcher,
            invalidations: self.invalidations,
            context: self.context,
            history_fill: self.history_fill,
        });
        self.server
    }
}

impl RiftMcp {
    /// Starts the index supervisor a served workspace deferred,
    /// asking the process's collection gate to build this worktree first. The one gate
    /// every index read passes, and a sync or a compaction, call it before they wait on
    /// the index. `sources` calls it and waits for no index of a local file, because a read
    /// of the index often follows. `initialize`, the listings, and any other tool call that
    /// reads no index do not, so they start no collection.
    pub(crate) async fn supervise(&self) {
        self.note_question();
        if self.deferred_supervisor.held().is_none() {
            return;
        }
        self.start_supervisor(true).await;
    }

    /// Asks for the preparation of the commit of a linked worktree with the first question about
    /// it. The main checkout prepares its own unasked.
    fn note_question(&self) {
        let peers = self.peers.as_ref();
        if peers.is_some_and(|peers| !peers.is_main(&self.root)) {
            self.validation.note_question();
        }
    }

    /// Starts the supervisor with no read behind it, so its whole build registers at the
    /// priority its root collects at.
    pub(crate) async fn supervise_unasked(&self) {
        self.start_supervisor(false).await;
    }

    /// The process's collection gate.
    pub(crate) fn collection_gate(&self) -> &crate::collection_gate::CollectionGate {
        &self.lanes.gate
    }

    /// Whether the history fill still waits for the supervisor's start.
    #[cfg(test)]
    pub(crate) fn history_fill_deferred(&self) -> bool {
        self.deferred_supervisor
            .held()
            .as_ref()
            .is_some_and(|parts| parts.history_fill.is_some())
    }

    /// Starts the supervisor over the deferred parts, once. A server whose supervisor
    /// was cancelled starts none: the task lock orders the start before the join of a
    /// stop, which cancels before it takes the task.
    async fn start_supervisor(&self, asked: bool) {
        let mut held = self.validation.task.lock().await;
        if self.validation.cancellation.is_cancelled() {
            return;
        }
        let Some(parts) = self.deferred_supervisor.held().take() else {
            return;
        };
        if asked {
            self.lanes.gate.ask(&self.root);
        }
        // The first read may start this supervisor from another worktree.
        let span = rift_tracing::info_span!(parent: None, "workspace.supervisor", component = "index", workspace = %self.root.display());
        if let Some(fill) = parts.history_fill {
            span.in_scope(|| fill.start());
        }
        tokio::spawn(span.clone().instrument(sample_preparation(
            Arc::clone(&self.published),
            Arc::clone(&self.validation),
        )));
        *held = Some(tokio::spawn(span.instrument(run_index_supervisor(
            parts.watcher,
            parts.invalidations,
            parts.context,
        ))));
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
                lanes: None,
                sync_configuration: None,
                peers: None,
            },
        )
        .await?;
        Ok(assembled.supervised().await)
    }

    /// Builds one workspace with a worker pool shared by its serving process, beside the
    /// other checkouts of its repository that process serves.
    ///
    /// The index supervisor waits for the first request that needs the index, see
    /// [`Self::supervise`].
    pub(crate) async fn build_with_storage_and_executor(
        root: &Path,
        limits: WorkspaceIndexLimits,
        storage: WorkspaceStorage,
        checkout: BuildCheckout,
        (lanes, peers): (WorkerLanes, crate::peers::PeerIndexes),
    ) -> Result<Self, RiftError> {
        rift_tracing::info!(
            component = "mcp",
            operation = "workspace.build",
            "assembling workspace"
        );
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
                lanes: Some(lanes),
                sync_configuration: None,
                peers: Some(peers),
            },
        )
        .await?;
        Ok(assembled.deferred())
    }

    /// Accepts startup configuration without blocking the serving runtime.
    async fn startup_configuration(root: &Path) -> Result<Box<ConfigurationState>, RiftError> {
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || Box::new(ConfigurationState::accept(&root)))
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
            CollectionLane,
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
                lanes: None,
                sync_configuration: None,
                peers: None,
            },
        )
        .await
    }

    /// Builds one workspace with the executor shared by its serving process, when supplied.
    async fn assemble_with_executor(
        root: PathBuf,
        limits: WorkspaceIndexLimits,
        watch: impl WatchWorkspace,
        spawn_lexical: impl FnOnce(
            Arc<SearchIndex>,
            CollectionLane,
            CancellationToken,
            Arc<str>,
        ) -> LexicalLane,
        options: AssembleOptions,
    ) -> Result<AssembledServer, RiftError> {
        let location = if let Some(storage) = &options.storage {
            storage.validate_owner(&root, &options.owner)?;
            Arc::clone(&storage.identity)
        } else {
            Arc::new(crate::storage::WorkspaceIdentity::open(&root)?)
        };
        let state_directory = location.state.clone();
        let identity = crate::identity::product_identity(options.checkout)
            .await
            .map_err(|error| {
                errors::server::read_task()
                    .operation("product identity")
                    .detail(error.to_string())
                    .error()
            })?;
        let analyzer_revision: Arc<str> = Arc::from(rift_analysis::analyzer_revision().0);
        let one_shot = options.sync_configuration.is_some();
        // Keep the accepted settings boxed through assembly and publication.
        let mut startup_configuration = match options.sync_configuration {
            Some(configuration) => configuration,
            None => Self::startup_configuration(&root).await?,
        };
        let lanes = Self::assembly_lanes(&location, &startup_configuration, options.lanes).await?;
        startup_configuration.startup_memory = Some(lanes.memory.limit());
        let files_max = startup_configuration.index_limits(limits)?.files_max();
        let (validation, invalidations) = if one_shot {
            IndexValidation::new_for_sync(files_max)
        } else {
            IndexValidation::new(files_max)
        };
        let _ = validation.workspace.set(Arc::clone(&location));
        let watcher = PendingWatcher::start(&root, &validation, watch);
        let published = Self::empty_publication(
            &root,
            &options.owner,
            limits,
            &startup_configuration,
            &validation,
            &lanes,
        )
        .await?;
        // The empty index validates the root before opening workspace storage.
        // A serving process supplies the owner it opened for foreground log
        // capture; that path creates `.rift` only below an already-existing root.
        location.check(&root)?;
        let storage = match options.storage {
            Some(storage) => storage,
            None => WorkspaceStorage::open_admitted(&root, location).await?,
        };
        let (activity, history) = if one_shot {
            (Arc::new(IdleTracker::new()), None)
        } else {
            Self::open_history_tier(
                Arc::clone(&storage.identity),
                &options.owner,
                &startup_configuration,
                &analyzer_revision,
                (validation.cancellation.clone(), lanes.gate.clone()),
                options.history_gate,
            )
            .await
        };
        let (history, history_fill) =
            history.map_or((None, None), |(lane, fill)| (Some(lane), Some(fill)));
        let search = Self::open_search_tier(
            &startup_configuration,
            &storage,
            &validation,
            &published,
            LexicalWrite::Hold,
            |index, cancellation| {
                let lane = spawn_lexical(
                    index,
                    lanes.collection.clone(),
                    cancellation,
                    analyzer_revision,
                );
                lane.track_reads(Arc::clone(&activity));
                lane.record_counts_in(state_directory, storage.election());
                lane
            },
        );
        Self::publish_assembly(AssemblyPublication {
            root,
            limits,
            identity,
            startup_configuration,
            lanes,
            validation,
            published,
            search,
            activity,
            history,
            peers: options.peers,
            one_shot,
            watcher,
            invalidations,
            history_fill,
        })
        .await
    }

    async fn assembly_lanes(
        location: &crate::storage::WorkspaceIdentity,
        startup_configuration: &ConfigurationState,
        configured: Option<WorkerLanes>,
    ) -> Result<WorkerLanes, RiftError> {
        let mut lanes = match configured {
            Some(lanes) => lanes,
            None => {
                WorkerLanes::for_configuration(&startup_configuration.worker_configuration(), None)?
            }
        };
        // Every assembled server resolves workspace storage, and a Git workspace's index
        // lives in the repository store, so reads and publications share one repository cache.
        if let Some(repository) = location.repository.clone() {
            let content_cache = lanes.content_cache();
            lanes.content_cache = lanes
                .read
                .run("repository index open", move || {
                    content_cache.for_location(repository)
                })
                .await?;
        }
        Ok(lanes)
    }

    async fn publish_assembly(parts: AssemblyPublication) -> Result<AssembledServer, RiftError> {
        let AssemblyPublication {
            root,
            limits,
            identity,
            startup_configuration,
            lanes,
            validation,
            published,
            search,
            activity,
            history,
            peers,
            one_shot,
            watcher,
            invalidations,
            history_fill,
        } = parts;
        let SearchTier {
            search_index,
            ranking_weights,
            pattern_bounds,
            lexical,
            population,
        } = search;
        let (local_views, retrieval_views) = Self::assembly_views(&validation, &published)?;
        let source_root = published.reads.workspace_index().root().to_path_buf();
        let published = Arc::new(RwLock::new(IndexState {
            current: published,
            failure: None,
        }));
        let mut context = index_supervisor_context(
            &root,
            limits,
            &published,
            &validation,
            &lanes,
            &population,
            &lexical,
        );
        // A workspace served alone folds its own edits, so it is its own main checkout. A
        // one-shot build ends with its first publication.
        let peer_indexes = peers
            .clone()
            .or_else(|| (!one_shot).then(|| crate::peers::PeerIndexes::new(&root)));
        if let Some(peers) = peer_indexes {
            peers.serve(&root, &published, &validation);
            context.peers = Some(peers);
        }
        let supervisor_cancellation = Arc::new(validation.cancellation.clone().drop_guard());
        let (definitions, bindings) = startup_configuration.lsp_runtime_configuration();
        let engines = Arc::new(EngineHold::new(root.clone(), definitions, bindings));
        let budget = Arc::clone(&lanes.memory);
        engines
            .held()
            .set_python_budget(move |bytes| budget.python_engine(bytes));
        validation.feed_engines(Arc::clone(&engines));
        lanes.memory.workspace(&validation);
        let streams = ListenStreams::new(CheckoutWatch::of(&root).await);
        let server = Self {
            root: root.clone(),
            source_root,
            commit_snapshots: Arc::clone(&validation.commit_snapshots),
            identity,
            limits,
            published,
            peers,
            repository: Arc::default(),
            validation,
            supervisor_cancellation,
            lanes,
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
            #[cfg(test)]
            waiting_for_preparation: Arc::default(),
            #[cfg(test)]
            hold_tool_workers: false,
            tool_router: Self::tool_router(),
            local_views,
            retrieval_views,
            candidate_responses: Arc::default(),
            installed_analyses: Arc::default(),
            deferred_supervisor: Arc::default(),
            streams,
        };
        Ok(AssembledServer {
            server,
            watcher,
            invalidations,
            context,
            history_fill,
        })
    }

    fn assembly_views(
        validation: &IndexValidation,
        published: &Arc<PublishedWorkspace>,
    ) -> Result<AssemblyViews, RiftError> {
        let local_views = Arc::new(std::sync::OnceLock::from(
            rift_server::LocalSymbolViews::new(crate::http::token_entropy(
                "captured view identity",
            )?),
        ));
        let retrieval_views = Arc::new(rift_server::LocalSymbolViews::new(
            crate::http::token_entropy("retrieval view identity")?,
        ));
        validation.feed_local_views(
            Arc::clone(&local_views),
            Arc::clone(&retrieval_views),
            published,
        );
        Ok((local_views, retrieval_views))
    }

    /// Creates the first publication without walking source files, then gives preparation
    /// ownership to the supervisor. The blocking pool owns root and provider validation.
    async fn empty_publication(
        root: &Path,
        owner: &rift_protocol::identity::SymbolNamespace,
        limits: WorkspaceIndexLimits,
        configuration: &ConfigurationState,
        validation: &IndexValidation,
        lanes: &WorkerLanes,
    ) -> Result<Arc<PublishedWorkspace>, RiftError> {
        let root = root.to_path_buf();
        let owner = owner.clone();
        let configuration = configuration.clone();
        let epoch = validation.observed_epoch();
        let state = validation
            .workspace
            .get()
            .map(|workspace| workspace.state.clone());
        let content_cache = lanes.content_cache();
        let (published, preparation) = lanes
            .read
            .run("empty workspace publication", move || {
                crate::validation::empty_workspace_preparation_with_owner(
                    (&root, &owner, state),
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
    /// counts, and the history lane that waits on them before each batch and gives way to
    /// the rebuilds `builds` counts, with its fill held for the supervisor's start.
    async fn open_history_tier(
        workspace: Arc<crate::storage::WorkspaceIdentity>,
        owner: &rift_protocol::identity::SymbolNamespace,
        configuration: &ConfigurationState,
        analyzer_revision: &str,
        (cancellation, builds): (CancellationToken, crate::collection_gate::CollectionGate),
        gate: Option<AnalysisGate>,
    ) -> (Arc<IdleTracker>, Option<(HistoryLane, HistoryFill)>) {
        let activity = Arc::new(IdleTracker::new());
        let task = ((Arc::clone(&activity), builds), cancellation, gate);
        let history = HistoryLane::open_with_owner(
            (workspace, owner),
            configuration,
            analyzer_revision,
            task,
        )
        .await;
        (activity, history)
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
        let population = PopulationLane::spawn(
            validation.cancellation.clone(),
            validation.observed_by_reads(),
        );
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
        let committing = !matches!(
            self.lexical
                .commit_report(current.reads.tree_revision())
                .state,
            LexicalCommitState::Settled
        ) || !self.lexical.trigrams_ready();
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

    /// The clone that serves one HTTP request. A `subscriptions/listen` stream it opens
    /// starts from the checkout count of this moment, before rmcp acknowledges the request.
    pub(crate) fn for_request(&self) -> Self {
        let mut serving = self.clone();
        serving.streams = self.streams.for_request();
        serving
    }

    /// Returns owned supervisor shutdown access for transport adapters.
    pub(crate) fn index_supervisor(&self) -> IndexSupervisor {
        IndexSupervisor {
            validation: Arc::clone(&self.validation),
        }
    }

    /// Fires `moved` each time the file watcher reports the workspace's `rift.toml`.
    pub(crate) fn report_configuration_edits(&self, moved: Arc<tokio::sync::Notify>) {
        self.validation.feed_configuration_edits(moved);
    }

    /// Runs the workspace under `settings`: its background work and its requests follow them
    /// as the server takes values over.
    pub(crate) fn follow_server_settings(&self, settings: ServerSettings) {
        self.validation.feed_server_settings(settings);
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

    #[doc = "Sends a report about Rift to its developers over HTTPS.\n\nLeave out secrets, personal data and private source. Show the user any exact excerpt from the conversation, and ask before you send it."]
    #[tool(
        title = "Send feedback",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = true
        )
    )]
    async fn feedback(
        &self,
        Parameters(params): Parameters<rift_protocol::feedback::FeedbackParams>,
    ) -> Result<Json<rift_protocol::feedback::FeedbackResult>, ToolFailure> {
        crate::feedback::submit(params)
            .await
            .map(Json)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Submit))
    }

    #[doc = "Lists the symbols, the files and the Git submodules that differ between two states of the repository. A file has an entry of its own where text outside the listed symbols differs.\n\n`from` and `to` are contexts, written as in the other tools. Each names its worktree as in the other tools; with one checkout, each defaults to its live files."]
    #[tool(title = "Compare two states", annotations(read_only_hint = true))]
    async fn change(
        &self,
        Parameters(params): Parameters<rift_protocol::change::ChangeParams>,
    ) -> Result<Json<rift_protocol::change::ChangeToolResult>, ToolFailure> {
        let root = self.root.clone();
        let (params, from, to) = self
            .lanes
            .read
            .run("change context resolution", move || {
                crate::context::change_selection(&root, params)
            })
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        let compare = || Box::pin(self.compared_states(params.clone()));
        let mut answer = self.over_resting_files(compare).await?;
        answer.from = Some(from);
        answer.to = Some(to);
        Ok(Json(answer.into()))
    }

    #[doc = "Rift will fetch a symbol (or list of symbols) from the index at a given context (with one checkout, the default is its live files)."]
    #[tool(title = "Read symbols", annotations(read_only_hint = true))]
    async fn symbols(
        &self,
        Parameters(params): Parameters<rift_protocol::mcp_symbol::SymbolsParams>,
        extensions: rmcp::model::Extensions,
    ) -> Result<Json<rift_protocol::mcp_symbol::SymbolsResult>, ToolFailure> {
        // A request the parameters refuse is refused before its context is resolved.
        let resolved = match params.request(None) {
            Ok(_) => self.call_context(params.context.as_ref()).await,
            Err(error) => Err(error),
        };
        let result = match resolved
            .and_then(|(commit, context)| Ok((params.request(commit)?, context)))
        {
            Ok((request, context)) => {
                // Reading the symbol and attaching its edges must use the same tree.
                self.answered_from_one_tree("symbols", || {
                    Box::pin(async {
                        match Box::pin(self.read_symbols_with_libraries(request.clone())).await {
                            Ok(Json(mut answer)) => {
                                answer.context = Some(context.clone());
                                let mut result = rift_protocol::mcp_symbol::SymbolsResult::present(
                                    answer, &params,
                                );
                                let attached = self
                                    .attach_source_edges(&mut result, &params, &request)
                                    .await;
                                attached.map(|()| Json(result))
                            }
                            Err(failure) => Err(candidates::naming_context(
                                failure,
                                "symbols",
                                &params.symbol,
                                params.source.as_ref(),
                                &context,
                            )),
                        }
                    })
                })
                .await
            }
            Err(error) => Err(candidates::read_failure(error)),
        };
        if let Err(ToolFailure::Registered(failure, _)) = &result
            && let Some(operation) = extensions.get::<rift_tracing::Span>()
        {
            operation.record("error.type", failure.registered().slug().as_str());
        }
        result
    }

    #[doc = "Reads every edge of a symbol: what it calls, uses and contains, and what calls, uses and contains it. Each edge names the line where it is written. `edges` also asks the configured language server; `symbols` does not.\n\nUse `flows` for a path between two symbols."]
    #[tool(title = "Read edges", annotations(read_only_hint = true))]
    async fn edges(
        &self,
        Parameters(params): Parameters<rift_protocol::mcp_edges::EdgesParams>,
    ) -> Result<Json<rift_protocol::mcp_edges::EdgesToolResult>, ToolFailure> {
        params.request(None).map_err(candidates::read_failure)?;
        let (commit, context) = self
            .call_context(params.context.as_ref())
            .await
            .map_err(candidates::read_failure)?;
        let request = params.request(commit).map_err(candidates::read_failure)?;
        let mut answer = Box::pin(self.edges_answer(request, &params))
            .await
            .map_err(|failure| {
                candidates::naming_context(
                    failure,
                    "edges",
                    &params.symbol,
                    params.source.as_ref(),
                    &context,
                )
            })?;
        answer.context = Some(context);
        Ok(Json(answer))
    }

    #[doc = "Reads the code at a source address: a whole file or a byte range of it.\n\nPass one address or a list of up to 100. The answers of the other tools contain these addresses."]
    #[tool(title = "Read sources", annotations(read_only_hint = true))]
    async fn sources(
        &self,
        Parameters(params): Parameters<rift_protocol::mcp_sources::SourcesParams>,
    ) -> Result<Json<rift_protocol::mcp_sources::SourcesToolResult>, ToolFailure> {
        crate::context::QueryRevisions::scope(self.sources_at_revisions(params)).await
    }

    async fn sources_at_revisions(
        &self,
        params: rift_protocol::mcp_sources::SourcesParams,
    ) -> Result<Json<rift_protocol::mcp_sources::SourcesToolResult>, ToolFailure> {
        if params.page == 0
            || params.max_results == 0
            || params.max_results > rift_protocol::mcp_sources::SOURCES_MAX_RESULTS
        {
            let field = if params.page == 0 {
                "page"
            } else {
                "max_results"
            };
            return Err(errors::mcp::parameter_invalid()
                .tool("sources")
                .field(field)
                .accepted("page from 1 and max_results from 1 to 10000")
                .mcp()
                .tool_failure(wire::ErrorPhase::Read));
        }
        let (commit, context, worktree) = self
            .call_context_worktree(params.context.as_ref(), true)
            .await
            .map_err(candidates::read_failure)?;
        let mut answer = self
            .read_sources(
                &params,
                (commit.as_ref(), context.value.staged()),
                &worktree,
            )
            .await?;
        answer.context = Some(context);
        Ok(Json(answer))
    }

    #[doc = "Finds the paths from one symbol to another along their edges, shortest first.\n\nEach step names the kind of the edge that reaches it."]
    #[tool(title = "Find flows", annotations(read_only_hint = true))]
    async fn flows(
        &self,
        Parameters(params): Parameters<rift_protocol::mcp_flows::FlowsParams>,
    ) -> Result<Json<rift_protocol::mcp_flows::FlowsToolResult>, ToolFailure> {
        params.request(None).map_err(candidates::read_failure)?;
        let (commit, context) = self
            .call_context(params.context.as_ref())
            .await
            .map_err(candidates::read_failure)?;
        let request = params.request(commit).map_err(candidates::read_failure)?;
        let Json(mut answer) = Box::pin(self.read_flows(request)).await?;
        *answer.context_mut() = Some(context);
        Ok(Json(answer))
    }

    #[doc = "Runs a SPARQL query over symbols, sources, edges and commits.\n\n`SERVICE :search` finds text and names. At a revision or in staged files it finds names only: read the text with `sources`. Pass an address from the answer to `symbols`."]
    #[tool(name = "search", title = "Search", annotations(read_only_hint = true))]
    async fn search_query(
        &self,
        Parameters(params): Parameters<rift_protocol::query::QueryToolParams>,
    ) -> Result<Json<crate::output::QueryOutput>, ToolFailure> {
        crate::context::QueryRevisions::scope(self.search_at_revisions(params)).await
    }

    async fn search_at_revisions(
        &self,
        params: rift_protocol::query::QueryToolParams,
    ) -> Result<Json<crate::output::QueryOutput>, ToolFailure> {
        params.request(None).map_err(candidates::read_failure)?;
        let (commit, context) = self
            .call_context(params.context.as_ref())
            .await
            .map_err(candidates::read_failure)?;
        let request = params.request(commit).map_err(candidates::read_failure)?;
        let Json(mut output) =
            Box::pin(self.graph_query_in_context(request, params.context)).await?;
        if let rift_protocol::query::QueryReadResult::Results(result) = &mut output.result
            && result.context.is_none()
        {
            result.context = Some(context);
        }
        Ok(Json(output))
    }

    async fn graph_search(
        &self,
        params: SearchParams,
    ) -> Result<
        (
            rift_protocol::search_read::SearchReadResult,
            PublicationAgreement,
        ),
        ToolFailure,
    > {
        // Keep the full search future out of the request handler's Send check.
        let search: futures_util::future::BoxFuture<'_, _> =
            Box::pin(self.graph_search_over(params, SearchRows::Page, None));
        search.await
    }

    /// [`Self::graph_search`] for one search of a query, with the hits `rows` selects, over
    /// the publication `compared`; see [`Self::current_search_inputs`].
    async fn graph_search_over(
        &self,
        params: SearchParams,
        rows: SearchRows,
        compared: Option<&ResolvedWorkspace>,
    ) -> Result<
        (
            rift_protocol::search_read::SearchReadResult,
            PublicationAgreement,
        ),
        ToolFailure,
    > {
        use rift_protocol::search_read::SearchReadResult;

        if let Some(captured) = self.captured_query(&params, rows, compared).await? {
            return Ok(captured);
        }
        let (Json(page), publication) = self.search_result(params, rows, compared).await?;
        Ok((SearchReadResult::Results(Box::new(page)), publication))
    }

    async fn search_retrieval_call(
        &self,
        mut request: CallToolRequestParams,
    ) -> Result<CallToolResponse, ErrorData> {
        let written = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("context"))
            .and_then(serde_json::Value::as_str);
        let context = written
            .map(rift_protocol::context::ReadContext::parse)
            .transpose()
            .map_err(|error| error.mcp().tool_error(wire::ErrorPhase::Read))?;
        let omitted =
            written.is_some_and(rift_protocol::context::ReadContext::search_lacks_worktree);
        if let Some(context) = context.filter(|context| context.package().is_some()) {
            let scope = request
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get("scope"))
                .cloned()
                .map(serde_json::from_value::<SearchScope>)
                .transpose()
                .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?
                .unwrap_or(SearchScope::Local);
            let selected = async {
                if omitted && scope != SearchScope::Global {
                    self.require_package_worktree().await?;
                }
                self.package_request_plan(&context, omitted, self.request_deadline().await)
                    .await
            }
            .await;
            let plan = match selected {
                Ok(plan) => plan,
                Err(failure) => return failure.into_call_tool_result(),
            };
            request.arguments.get_or_insert_default().insert(
                "context".into(),
                plan.context.clone().without_owner().value().into(),
            );
            return plan
                .run(Box::pin(
                    plan.server
                        .search_retrieval_selected(request, Some(&plan.answer)),
                ))
                .await;
        }
        Box::pin(self.search_retrieval_selected(request, None)).await
    }

    async fn search_retrieval_selected(
        &self,
        request: CallToolRequestParams,
        selected: Option<&rift_protocol::context::AnswerContext>,
    ) -> Result<CallToolResponse, ErrorData> {
        let mut arguments = request.arguments.unwrap_or_default();
        let context = arguments
            .remove("context")
            .map(serde_json::from_value::<rift_protocol::context::ReadContext>)
            .transpose()
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        let capture = arguments
            .remove("capture")
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        let after = arguments
            .remove("after")
            .map(serde_json::from_value::<u64>)
            .transpose()
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?
            .unwrap_or(0);
        let mut params: SearchParams = match serde_json::from_value(arguments.into()) {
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
        if let Some(context) = &context {
            let (commit, _) = self
                .call_context(Some(context))
                .await
                .map_err(|error| error.mcp().tool_error(wire::ErrorPhase::Read))?;
            if params.scope == SearchScope::Global && context.package().is_some() {
                params.revision = rift_protocol::identity::candidate_context(Some(context))
                    .map_err(|error| error.mcp().tool_error(wire::ErrorPhase::Read))?
                    .1;
            } else if params.revision.is_none() {
                params.revision = commit;
            }
        }
        let extra = selected
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?
            .map_or(0, |value| {
                value.len() + candidates::RETRIEVAL_CONTEXT_KEY.len() + 32
            });
        let limit = crate::transport::ANSWER_BYTES_MAX.saturating_sub(extra);
        match self.retrieval_response(params, capture, after, limit).await {
            Ok(mut result) => {
                if let Some(selected) = selected {
                    result.meta.get_or_insert_default().insert(
                        candidates::RETRIEVAL_CONTEXT_KEY.to_owned(),
                        serde_json::to_value(selected)
                            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?,
                    );
                }
                crate::global::candidates::bounded_hits(
                    &result,
                    crate::transport::ANSWER_BYTES_MAX,
                    "the selected search page",
                )
                .map_err(|error| error.mcp().tool_error(wire::ErrorPhase::Read))?;
                Ok(CallToolResponse::Complete(result))
            }
            Err(failure) => failure.into_call_tool_result(),
        }
    }

    async fn search_result(
        &self,
        params: SearchParams,
        rows: SearchRows,
        compared: Option<&ResolvedWorkspace>,
    ) -> Result<(Json<SearchResult>, PublicationAgreement), ToolFailure> {
        if params.target == rift_protocol::read::SearchParamsTarget::Commit {
            return self
                .commit_search(params, rows)
                .await
                .map(|answer| (answer, PublicationAgreement::Unread));
        }
        if let Some(change) = params.change.clone() {
            return Box::pin(self.change_search((params, rows), change))
                .await
                .map(|answer| (answer, PublicationAgreement::Unread));
        }
        let Some(files) = git_files(params.revision.as_ref()) else {
            return rift_tracing::traced!(
                component = "search",
                operation = "search.request",
                async move { self.current_tree_search(params, rows, compared).await }
            )
            .await;
        };
        // The search index only ever holds the current tree, so a revision-addressed
        // search never consults it.
        let documentation = rift_index::SnapshotDocumentation::Collected;
        self.read_at((files, documentation), move |reads, ended, _| {
            let store = StoreAnswer::identifier_only();
            let references = EngineReferences::default();
            reads.search_until(&params, rows, &store, &references, &|| ended.is_cancelled())
        })
        .await
        .map(|answer| (answer, PublicationAgreement::Unread))
    }

    /// Answers a commit search from the history store under the current settings.
    async fn commit_search(
        &self,
        params: SearchParams,
        rows: SearchRows,
    ) -> Result<Json<SearchResult>, ToolFailure> {
        let deadline = self.request_deadline().await;
        ReadService::check_commit_selectors(&params).map_err(candidates::read_failure)?;
        let _awaited = self.history.as_ref().map(HistoryLane::awaited);
        loop {
            let published = self.history_publication(deadline).await?;
            let _ = REQUEST_TIME.try_with(RequestTime::start_tool);
            let reads = Arc::clone(&published.reads);
            if let Some(history) = &self.history {
                reads.attach_history_store(history.stored());
            }
            let asked = params.clone();
            let snapshots = GRAPH_HISTORY.try_with(Arc::clone).unwrap_or_default();
            let end = deadline.at();
            let check = self.workspace_check();
            let answer = self
                .lanes
                .read
                .run_while_awaited("commit search", move |cancelled| {
                    check()?;
                    let answer = reads.search_commit_snapshot(&asked, rows, &snapshots, &|| {
                        if cancelled.is_cancelled() || tokio::time::Instant::now() >= end {
                            return errors::server::read_cancelled().fail();
                        }
                        Ok(())
                    })?;
                    check()?;
                    Ok(answer)
                })
                .await;
            match answer {
                Err(error) if error.slug() == errors::server::read_unavailable::SLUG => {}
                result => {
                    return result
                        .map(Json)
                        .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read));
                }
            }
        }
    }

    /// A commit needs the accepted policy and may reuse files of the published
    /// index. It never needs a capture of the checkout. Keep this snapshot out of
    /// the slot a live read in the same answer uses for its validated publication.
    async fn commit_publication(&self) -> Result<Arc<PublishedWorkspace>, ToolFailure> {
        let published = Arc::clone(&read_published(&self.published).await.current);
        let root = self.root.clone();
        let limits = self.limits;
        let cache = self.lanes.content_cache();
        let validation = Arc::clone(&self.validation);
        let published = self
            .lanes
            .read
            .run_while_awaited("revision configuration", move |_| {
                let workspace = validation.workspace.get();
                if let Some(workspace) = workspace {
                    workspace.check(&root)?;
                }
                if configuration_file_state(&root) == published.configuration.file_state {
                    return Ok(published);
                }
                // A new policy can change visibility, limits or history access.
                // Use the same empty index as at startup under the new rules.
                // The supervisor owns the checkout's actual preparation.
                let configuration = published.configuration.reload(&root);
                if let Err(error) = &configuration.accepted {
                    return Err(error.as_ref().clone());
                }
                let owner = published.reads.workspace_index().namespace();
                let state = workspace.map(|workspace| workspace.state.clone());
                let (selected, _) = crate::validation::empty_workspace_preparation_with_owner(
                    (&root, owner, state),
                    limits,
                    configuration,
                    validation.observed_epoch(),
                    &cache,
                )?;
                Ok(selected)
            })
            .await
            .map_err(candidates::read_failure)?;
        Self::revision_configuration(&published)?;
        Ok(published)
    }

    async fn commit_workspace(&self) -> Result<ResolvedWorkspace, ToolFailure> {
        let mut resolved =
            ResolvedWorkspace::current(self.commit_publication().await?, Duration::ZERO);
        resolved.read = StoreRead::Commits;
        Ok(resolved)
    }

    /// A search of history, on its own or within a query at a commit, waits only
    /// for the selected commits. Both use the same readiness budget and progress.
    async fn history_publication(
        &self,
        deadline: RequestDeadline,
    ) -> Result<Arc<PublishedWorkspace>, ToolFailure> {
        let _ = REQUEST_TIME.try_with(|time| time.unfinished.set(Some(Unfinished::History)));
        if deadline.is_spent() {
            return Err(self.history_readiness_failure(deadline).await);
        }
        let published = match tokio::time::timeout_at(deadline.at(), self.selected_history()).await
        {
            Ok(published) if !deadline.is_spent() => published,
            Ok(_) | Err(_) => return Err(self.history_readiness_failure(deadline).await),
        };
        let _ = REQUEST_TIME.try_with(|time| time.unfinished.take());
        published
    }

    /// Waits for the selected commits. Working-tree preparation and lexical writes
    /// can proceed independently.
    async fn selected_history(&self) -> Result<Arc<PublishedWorkspace>, ToolFailure> {
        let progress = self.history.as_ref().and_then(|lane| {
            let stored = lane.stored();
            let already_read = GRAPH_HISTORY
                .try_with(|snapshots| stored.has_snapshot(snapshots))
                .unwrap_or(false);
            (!already_read).then(|| stored.progress())
        });
        loop {
            let changed = progress.as_ref().map(|progress| progress.changed());
            let published = self.commit_publication().await?;
            self.supervise().await;
            if let Some(changed) = changed
                && !self.history_ready(&published.reads).await
            {
                changed.await;
                continue;
            }
            return Ok(published);
        }
    }

    async fn history_readiness_failure(&self, deadline: RequestDeadline) -> ToolFailure {
        let detail = self.history_readiness_stall(deadline.waited()).await;
        Self::readiness_error_with_detail(detail)
            .mcp()
            .tool_failure(wire::ErrorPhase::Read)
    }

    async fn history_readiness_stall(&self, waited: Duration) -> String {
        let progress = self
            .index_status()
            .await
            .progress_text(|count| count.to_string());
        self.history_fill_stall(&progress, waited)
            .unwrap_or_else(|| {
                format!(
                    "{progress}; waiting for selected revisions after {}ms",
                    waited.as_millis()
                )
            })
    }

    /// Counts `change` among the comparisons that wait for the commit `HEAD` names, when a side
    /// names it, and begins its preparation: the event of a commit made right before can still
    /// be on its way. The count is held from before the wait for the publication, so the commit
    /// is read beside the build of a save made after it.
    async fn await_compared_commit(
        &self,
        change: &rift_protocol::change::ChangeSelection,
    ) -> Result<Option<rift_server::AwaitedCommit>, ToolFailure> {
        let root = self.root.clone();
        let (current, _) = read_published(&self.published).await.snapshot();
        // A comparison can already be waiting behind the preparation of HEAD
        // in the shared pool. Let that preparation proceed during discovery.
        let awaited = (change.from.revision.is_some() || change.to.revision.is_some())
            .then(|| current.reads.await_commit());
        let (reads, named) = (Arc::clone(&current.reads), change.clone());
        let Some(head) = self
            .lanes
            .read
            .run("compared commit discovery", move || {
                rift_server::comparison_settings(&root, &named)?;
                Ok(reads.compared_head(&named))
            })
            .await
            .map_err(candidates::read_failure)?
        else {
            return Ok(None);
        };
        self.note_question();
        let preparer = CommitPreparer {
            root: &self.root,
            published: &self.published,
            validation: &self.validation,
            lanes: &self.lanes,
            peers: self.peers.as_ref(),
        };
        drop(preparer.begin(&head).await);
        Ok(awaited)
    }

    /// The published state of each other checkout whose live files `change` compares, read as a
    /// question that names that checkout is: it is opened and indexed when nobody asked about
    /// it yet, and the wait for it ends at `deadline`. Empty when this server serves alone.
    async fn compared_checkouts(
        &self,
        change: &rift_protocol::change::ChangeSelection,
        deadline: RequestDeadline,
    ) -> Result<OtherCheckouts, ToolFailure> {
        let failed = |error: RiftError| error.mcp().tool_failure(wire::ErrorPhase::Read);
        let named = [&change.from, &change.to]
            .into_iter()
            .filter(|side| side.worktree.is_some() && side.revision.is_none() && !side.cached)
            .filter(|side| side.profile.is_none() && side.submodule.is_none())
            .cloned()
            .collect::<Vec<_>>();
        let Some(peers) = self.peers.as_ref().filter(|_| !named.is_empty()) else {
            return Ok(OtherCheckouts::default());
        };
        let root = self.root.clone();
        let roots = self
            .lanes
            .read
            .run("compared worktree discovery", move || {
                let mut roots = std::collections::BTreeSet::new();
                for side in &named {
                    roots.insert(rift_server::local_source_root(&root, side)?.0);
                }
                roots.remove(&root);
                Ok(roots)
            })
            .await
            .map_err(failed)?;
        let mut others = OtherCheckouts::default();
        for root in roots {
            // The request and the open share a deadline. Either timer can fire first.
            let _ = REQUEST_TIME.try_with(|time| time.opening.set(Some(root.clone())));
            let opened = tokio::time::timeout_at(deadline.at(), peers.opened(root.clone()))
                .await
                .unwrap_or_else(|_elapsed| {
                    errors::server::read_unavailable()
                        .operation("worktree opening")
                        .detail(deadline.worktree_opening(&root))
                        .fail()
                })
                .map_err(failed)?;
            let _ = REQUEST_TIME.try_with(|time| time.opening.take());
            let Some((server, activity)) = opened else {
                continue;
            };
            let resolved = Box::pin(server.wait_for_publication(
                wire::ErrorPhase::Read,
                deadline,
                StoreRead::Unread,
            ))
            .await?;
            if let Some(refusal) = &resolved.current_tree_refusal {
                return refusal
                    .as_ref()
                    .mcp()
                    .tool_failure(wire::ErrorPhase::Read)
                    .fail();
            }
            others.activities.push(activity);
            others.checkouts.push(rift_server::ComparedCheckout {
                reads: Arc::clone(&resolved.published.reads),
                configuration: resolved
                    .published
                    .configuration
                    .accepted_for_tool(wire::ErrorPhase::Read)?,
            });
        }
        Ok(others)
    }

    /// The checkouts a comparison of `change` holds while it runs.
    #[cfg(test)]
    pub(crate) async fn held_checkouts(
        &self,
        change: &rift_protocol::change::ChangeSelection,
    ) -> Result<OtherCheckouts, ToolFailure> {
        let deadline = self.request_deadline().await;
        self.compared_checkouts(change, deadline).await
    }

    /// Only this caller can use the result. Stop when its request ends or the server stops.
    async fn run_comparison<T: Send + 'static>(
        &self,
        operation: &'static str,
        selection: rift_protocol::change::ChangeSelection,
        compare: impl FnOnce(
            &rift_protocol::change::ChangeSelection,
            &CancellationToken,
        ) -> Result<T, RiftError>
        + Send
        + 'static,
    ) -> Result<T, RiftError> {
        let root = self.root.clone();
        let check = self.workspace_check();
        tokio::select! {
            biased;
            () = self.validation.cancellation.cancelled() => errors::server::read_cancelled().fail(),
            result = self.lanes.read.run_while_awaited(operation, move |ended| {
                check()?;
                rift_server::comparison_settings(&root, &selection)?;
                let answer = compare(&selection, ended)?;
                check()?;
                Ok(answer)
            }) => result,
        }
    }

    /// Compares the two states `params` selects, over one publication.
    async fn compared_states(
        &self,
        params: rift_protocol::change::ChangeSelection,
    ) -> Result<rift_protocol::change::ChangeResult, ToolFailure> {
        let deadline = self.request_deadline().await;
        let (resolved, mut awaited, others) = self.comparison_workspace(&params, deadline).await?;
        let configuration = resolved
            .published
            .configuration
            .accepted_for_tool(wire::ErrorPhase::Read)?;
        let saved = [&params.from, &params.to]
            .iter()
            .any(|side| side.revision.is_none() && !side.cached);
        if saved && let Some(refusal) = &resolved.current_tree_refusal {
            return refusal
                .as_ref()
                .mcp()
                .tool_failure(wire::ErrorPhase::Read)
                .fail();
        }
        let RevisionRead { root, .. } = self.revision_read(&resolved.published)?;
        let current = rift_server::ComparedCheckout {
            reads: Arc::clone(&resolved.published.reads),
            configuration,
        };
        let limits = current.reads.workspace_limits();
        if two_commits(&params)
            && let Some(answer) = Box::pin(self.commit_answer(
                root.clone(),
                params.clone(),
                current.clone(),
                &mut awaited,
                deadline.asked(),
            ))
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?
        {
            return Ok(answer);
        }
        let comparing = match &awaited {
            Some(_) => {
                let comparing = current.reads.comparing();
                tokio::time::timeout_at(deadline.at(), comparing).await.ok()
            }
            None => None,
        };
        let OtherCheckouts {
            checkouts,
            activities,
        } = others;
        let listing = self.lanes.memory.listing();
        self.run_comparison("contribution comparison", params, move |params, awaited| {
            let _held = (comparing, activities);
            let ended = || awaited.is_cancelled();
            let reads = rift_server::ComparedReads::beside(&current, &checkouts, deadline.asked())
                .with_listing(&listing);
            rift_server::local_change(&root, params, reads, limits, &ended)
        })
        .await
        .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))
    }

    fn moving_file(&self, error: &RiftError) -> Option<String> {
        error.context().find_map(|(key, value)| {
            let path = Path::new(&value);
            let relative = path.strip_prefix(&self.root).unwrap_or(path);
            (key == "path").then(|| relative.display().to_string())
        })
    }

    /// Runs `compare`, and again over the next publication when a file it reads moved after its
    /// publication was taken: at most [`INDEX_CAPTURE_ATTEMPTS_MAX`] times in all, within the one
    /// deadline of the request.
    ///
    /// # Errors
    ///
    /// Returns the failure of the comparison, and a refusal when files moved under each of them.
    async fn over_resting_files<T, Answer>(
        &self,
        compare: impl Fn() -> Answer,
    ) -> Result<T, ToolFailure>
    where
        Answer: std::future::Future<Output = Result<T, ToolFailure>>,
    {
        let deadline = self.request_deadline().await;
        let mut moved = BTreeSet::new();
        for attempt in 1..=INDEX_CAPTURE_ATTEMPTS_MAX {
            let answer = LIST_DEADLINE.scope(deadline, compare()).await;
            let Err(ToolFailure::Registered(failure, _)) = &answer else {
                return answer;
            };
            if !files_moved(failure.registered()) {
                return answer;
            }
            moved.extend(self.moving_file(failure.registered()));
            rift_tracing::debug!(
                component = "change",
                operation = "change.compare",
                attempt,
                "files moved under a comparison"
            );
            if attempt == INDEX_CAPTURE_ATTEMPTS_MAX || deadline.is_spent() {
                break;
            }
            tokio::time::sleep(INDEX_DEBOUNCE).await;
        }
        let current = Arc::clone(&read_published(&self.published).await.current);
        let detail = moving_files_warning(&current, moved.iter().map(String::as_str)).map_or_else(
            || {
                "Files kept changing during the comparison. Retry once they stop changing."
                    .to_owned()
            },
            |warning| format!("Files changed during the comparison. {warning}"),
        );
        errors::server::read_unavailable()
            .operation("comparison")
            .detail(detail)
            .error()
            .mcp()
            .tool_failure(wire::ErrorPhase::Read)
            .fail()
    }

    /// Compares the committed revision `change` names against another revision or the
    /// working tree, and answers the declarations the two sides hold differently.
    ///
    /// A committed side is read from the workspace's git objects with no checkout, under
    /// the same `[source]` policy and bounds a revision read applies, and
    /// `[providers.history] enabled = false` refuses the comparison the same way. The
    /// working-tree side is the current publication's index, resolved once here, and a
    /// recorded rebuild failure refuses it, as it refuses any current-tree read. The search
    /// index never takes part.
    async fn change_search(
        &self,
        (params, rows): (SearchParams, SearchRows),
        change: rift_protocol::change::ChangeSelection,
    ) -> Result<Json<SearchResult>, ToolFailure> {
        let root = self.root.clone();
        let change = self
            .lanes
            .read
            .run("comparison revisions", move || {
                let mut change = change;
                rift_server::pin_comparison(&root, &mut change)?;
                Ok(change)
            })
            .await
            .map_err(candidates::read_failure)?;
        let compare = || Box::pin(self.compared_search((params.clone(), rows), change.clone()));
        self.over_resting_files(compare).await
    }

    /// One attempt of [`Self::change_search`], over one publication.
    async fn compared_search(
        &self,
        (params, rows): (SearchParams, SearchRows),
        change: rift_protocol::change::ChangeSelection,
    ) -> Result<Json<SearchResult>, ToolFailure> {
        let deadline = self.request_deadline().await;
        let (resolved, mut awaited, others) = self.comparison_workspace(&change, deadline).await?;
        // A committed head reads no publication, so only the working tree answers for the
        // publication's lag or a Git workspace's refusal of it.
        if ((change.from.revision.is_none() && !change.from.cached)
            || (change.to.revision.is_none() && !change.to.cached))
            && let Some(refusal) = &resolved.current_tree_refusal
        {
            return refusal
                .as_ref()
                .mcp()
                .tool_failure(wire::ErrorPhase::Read)
                .fail();
        }
        let RevisionRead { root, limits, .. } = self.revision_read(&resolved.published)?;
        let current = rift_server::ComparedCheckout {
            reads: Arc::clone(&resolved.published.reads),
            configuration: resolved
                .published
                .configuration
                .accepted_for_tool(wire::ErrorPhase::Read)?,
        };
        if two_commits(&change) {
            let (pagination, paths) = rift_server::CommitPage::search(&root, &params, rows)
                .map_err(candidates::read_failure)?;
            let page = crate::stored_answers::SearchPage {
                root: root.clone(),
                paths,
                files: crate::stored_answers::exact_files(&params),
                source: params.include.source,
                answer: SearchResult {
                    text_revisions: Vec::new(),
                    view: None,
                    revision: None,
                    results: Vec::new(),
                    pagination,
                    warnings: Vec::new(),
                },
            };
            if let Some((_, page)) = Box::pin(self.commit_page(
                (root.clone(), deadline.asked()),
                change.clone(),
                current.clone(),
                &mut awaited,
                page,
            ))
            .await
            .map_err(candidates::read_failure)?
            {
                return Ok(Json(page.answer));
            }
        }
        let comparing = match &awaited {
            Some(_) => {
                let comparing = current.reads.comparing();
                tokio::time::timeout_at(deadline.at(), comparing).await.ok()
            }
            None => None,
        };
        let OtherCheckouts {
            checkouts,
            activities,
        } = others;
        let listing = self.lanes.memory.listing();
        let answer = Box::pin(self.run_comparison(
            "revision comparison read",
            change,
            move |change, awaited| {
                let _held = (comparing, activities);
                let (params, ended) = ((&params, rows), || awaited.is_cancelled());
                let reads =
                    rift_server::ComparedReads::beside(&current, &checkouts, deadline.asked())
                        .with_listing(&listing);
                rift_server::search_change(&root, params, change, reads, limits, &ended)
            },
        ))
        .await
        .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        Ok(Json(answer))
    }

    /// Ranks and reads one current-tree search against one publication.
    ///
    /// The store answers only for the tree it was stamped with, so a store that has moved
    /// past the captured publication ends this attempt rather than ranking rows the answer
    /// cannot place. The next attempt captures the publication the store already holds, and
    /// the bound is the same one `reconcile_workspace` applies to a tree that keeps moving.
    /// Once the first publication arrives, reference waits and later captures
    /// share the remaining time of the search.
    ///
    /// A request that cannot capture a matched store waits until its read deadline and
    /// fails through the shared readiness path with indexing progress.
    async fn current_tree_search(
        &self,
        params: SearchParams,
        rows: SearchRows,
        compared: Option<&ResolvedWorkspace>,
    ) -> Result<(Json<SearchResult>, PublicationAgreement), ToolFailure> {
        let (resolved, ranking, references, deadline) =
            self.current_search_inputs(&params, compared).await?;
        Box::pin(self.route_current_tree_search(
            resolved,
            (params, rows),
            ranking.answer,
            ranking.warnings,
            references,
            deadline,
        ))
        .await
    }

    /// The publication one search reads, with its ranking and references.
    ///
    /// The first attempt takes `compared` where the caller has one: a publication this
    /// request compared with the tree, and compares again after the search. An edit between
    /// the two starts the query over. Every further attempt compares the tree itself, because the
    /// store or the tree may have moved past `compared`.
    async fn current_search_inputs(
        &self,
        params: &SearchParams,
        compared: Option<&ResolvedWorkspace>,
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
        let mut resolved = match compared {
            Some(compared) => {
                self.with_search_context(compared.clone(), params, deadline)
                    .await?
            }
            None => self.search_workspace(params, deadline).await?,
        };
        let mut landed = self.lexical.landed();
        let mut ranking = self.ranking(params, &resolved.published).await?;
        for _retry in 1..INDEX_CAPTURE_ATTEMPTS_MAX {
            // A spent deadline ends the retries before a landed ranking does: another
            // capture has nothing left to wait with, so it would only refuse.
            if deadline.is_spent() || ranking.is_some() {
                break;
            }
            if self.lexical.whole_unwritten() {
                if tokio::time::timeout_at(deadline.at(), landed)
                    .await
                    .is_err()
                {
                    break;
                }
                landed = self.lexical.landed();
            }
            resolved = self.search_workspace(params, deadline).await?;
            ranking = self.ranking(params, &resolved.published).await?;
        }
        let requested = params;
        let outcome = tokio::time::timeout_at(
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
        .await;
        let Ok(outcome) = outcome else {
            return Err(self
                .readiness_failure(wire::ErrorPhase::Read, deadline)
                .await);
        };
        let (resolved, ranking, mut references) = outcome?;
        let callee_warnings = self
            .name_package_callees(&resolved, &mut references, deadline)
            .await;
        let Some(mut ranking) = ranking else {
            return Err(self
                .readiness_failure(wire::ErrorPhase::Read, deadline)
                .await);
        };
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
        (params, rows): (SearchParams, SearchRows),
        answer: StoreAnswer,
        warnings: Vec<ReadWarning>,
        references: EngineReferences,
        deadline: RequestDeadline,
    ) -> Result<(Json<SearchResult>, PublicationAgreement), ToolFailure> {
        let references = Arc::new(references);
        if params.pattern.is_some() && !params.scope.is_project() {
            let params = (params, rows);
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
            let params = (params, rows);
            let mut answer = self
                .current_tree_search_selected(&resolved, params, answer, references)
                .await?;
            answer.0.warnings.extend(warnings);
            return Ok((answer, PublicationAgreement::Unread));
        };

        let limit = rows
            .limit(&params)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;

        let collected = project_search_page(&params);
        let collected = (collected, SearchRows::Every);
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
                    captured_package_search(&client, requested, parsed, &packages).await
                },
            )
            .await?;
        let publication = if route.client.is_some() && route.has_remote_owners {
            remote
                .publication
                .take()
                .map_or(PublicationAgreement::Unread, PublicationAgreement::Read)
        } else {
            PublicationAgreement::Unread
        };
        let remote_warnings = std::mem::take(&mut remote.candidates.warnings);
        let mut answer = self
            .lanes
            .read
            .analyze("merge search hits", move || {
                merge_search(&params, limit, local, remote.candidates)
            })
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        answer.warnings.extend(remote_warnings);
        answer.warnings.extend(route.warnings());
        Ok((Json(answer), publication))
    }

    /// Routes one current-tree `pattern` search whose `scope` reaches packages: the
    /// project's matches come from the published snapshot, `global` verifying no project
    /// file, and the package matches from the global API's pattern search. The
    /// page arguments are accepted and the project side reads first, so a pattern the
    /// server refuses spends no global request.
    async fn route_pattern_search(
        &self,
        resolved: ResolvedWorkspace,
        (params, rows): (SearchParams, SearchRows),
        answer: StoreAnswer,
        warnings: Vec<ReadWarning>,
        references: Arc<EngineReferences>,
        deadline: RequestDeadline,
    ) -> Result<(Json<SearchResult>, PublicationAgreement), ToolFailure> {
        let limit = rows
            .limit(&params)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        let collected = project_search_page(&params);
        let local = self
            .awaited_tree_operation(&resolved, move |reads, awaited| {
                reads.prepare_pattern(&collected, &answer, &references, &|| awaited.is_cancelled())
            })
            .await?;
        let configuration = resolved.published.configuration.global_configuration();
        let read_context = ReadContext::accepted(
            &resolved.published.reads,
            &params.scope,
            params.revision.as_ref(),
            &params.packages,
            &configuration.registries,
        )
        .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        let local = Arc::new(local);
        let held = Arc::clone(&local);
        let reads = Arc::clone(&resolved.published.reads);
        let target = params.target;
        let local_matches = (local.file_count(), limit, move || {
            self.lanes
                .read
                .run_while_awaited("select pattern source", move |token| {
                    reads.pattern_hits(target, &held, &|| token.is_cancelled())
                })
        });
        let requested = &params;
        let (route, remote) = self
            .global_read(
                deadline,
                &configuration,
                &read_context,
                |client, packages| async move {
                    package_patterns(&client, requested, &packages, local_matches).await
                },
            )
            .await?;
        let publication = if route.client.is_some() && route.has_remote_owners {
            remote
                .publication
                .clone()
                .map_or(PublicationAgreement::Unread, PublicationAgreement::Read)
        } else {
            PublicationAgreement::Unread
        };
        let mut answer = self
            .awaited_tree_read(&resolved, move |reads, awaited| {
                let collected = project_search_page(&params);
                reads.finish_pattern(
                    (&collected, SearchRows::Every),
                    &local,
                    &|| awaited.is_cancelled(),
                    |mut project| {
                        project.warnings.extend(warnings);
                        merge_patterns(&params, limit, project, remote)
                    },
                )
            })
            .await?;
        answer.0.warnings.extend(route.warnings());
        Ok((answer, publication))
    }

    /// Resolves the package context and reads every selected package within one deadline.
    async fn global_read<T, Read, Answer>(
        &self,
        deadline: RequestDeadline,
        configuration: &rift_protocol::configuration::GlobalConfiguration,
        read_context: &ReadContext,
        read: Read,
    ) -> Result<(GlobalRoute, T), ToolFailure>
    where
        T: Default,
        Read: FnOnce(
            rift_cloud_client::GlobalClient,
            Vec<rift_cloud_client::PackageIdentity>,
        ) -> Answer,
        Answer: std::future::Future<Output = Result<T, RiftError>>,
    {
        let mut route = Box::pin(
            self.global
                .route(configuration, read_context, deadline.at()),
        )
        .await;
        if let crate::global::RouteState::Unavailable { class, .. } = route.state {
            if deadline.is_spent() {
                return Err(deadline_failure("global read", GLOBAL_READ_STEP, deadline));
            }
            let detail = if class == rift_protocol::read::GlobalFailureClass::Timeout {
                "a request to the global API passed its deadline without an answer"
            } else {
                "the global API did not answer the selected package read"
            };
            return Err(errors::server::read_unavailable()
                .operation("global read")
                .detail(detail)
                .mcp()
                .tool_failure(wire::ErrorPhase::Read));
        }
        let (Some(client), true) = (route.client.clone(), route.has_remote_owners) else {
            return Ok((route, T::default()));
        };
        let packages = route.remote_packages.clone();
        let read = Box::pin(read(client.clone(), packages));
        match client.answer_by(deadline.at(), "global read", read).await {
            Ok(answer) => Ok((route, answer)),
            Err(error) => {
                route.discard_remote(&error);
                if deadline.is_spent() {
                    return Err(deadline_failure("global read", GLOBAL_READ_STEP, deadline));
                }
                Err(error.mcp().tool_failure(wire::ErrorPhase::Read))
            }
        }
    }

    /// Executes one search against the published snapshot `resolved` captured. A `pattern`
    /// search stops matching files once its caller stops waiting.
    async fn current_tree_search_selected(
        &self,
        resolved: &ResolvedWorkspace,
        (params, rows): (SearchParams, SearchRows),
        answer: StoreAnswer,
        references: Arc<EngineReferences>,
    ) -> Result<Json<SearchResult>, ToolFailure> {
        rift_tracing::traced!(
            component = "search",
            operation = "search.read",
            async move {
                rift_tracing::debug!("search read started");
                self.awaited_tree_read(resolved, move |reads, awaited| {
                    reads.search_until(&params, rows, &answer, &references, &|| {
                        awaited.is_cancelled()
                    })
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
        Err(refuse_moved_tree("engine references")
            .mcp()
            .tool_failure(wire::ErrorPhase::Read))
    }

    /// Resolves references against one unchanged current-tree publication.
    ///
    /// `None` asks the caller to capture a fresh publication after source or configuration
    /// movement.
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
        if params.traversal.is_none() {
            return Ok(Some(EngineReferences::default()));
        }
        let walk_deadline = deadline.walk_end(resolved.capture_elapsed);
        let engines = self.engine_pool_for(&resolved.published).await;
        if !uses_engine_references(&resolved.published.reads, &engines, params)
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?
        {
            return Ok(Some(EngineReferences::default()));
        }
        self.python_files(resolved)
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        let roots = self
            .callee_roots(&resolved.published, &engines, params)
            .await?;
        // Engine startup can still be in progress when the outer request timer fires.
        let _ = REQUEST_TIME.try_with(|time| {
            time.unfinished.set(Some(Unfinished::Step(
                "the language engine read".to_owned(),
            )));
        });
        let references = Box::pin(resolve_engine_references(
            &resolved.published.reads,
            &engines,
            params,
            (walk_deadline, &roots),
        ))
        .await;
        if !deadline.is_spent() {
            let _ = REQUEST_TIME.try_with(|time| time.unfinished.take());
        }
        let mut references =
            references.map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        if references
            .package_callees()
            .iter()
            .any(rift_server::PackageCallee::needs_installed_position)
        {
            let accepted = resolved
                .published
                .configuration
                .accepted_for_tool(wire::ErrorPhase::Read)?;
            let tree = self.root.clone();
            let kept = Arc::clone(&self.installed_analyses);
            let refusals = Arc::clone(&resolved.published.engine_inventory.refusals);
            references = self
                .lanes
                .read
                .run("installed declaration positions", move || {
                    let mut analyses = candidates::InstalledAnalyses::default();
                    references.name_installed_positions(|callee| {
                        analyses.installed_declaration(
                            &kept, callee, &roots, &tree, &accepted, &refusals,
                        )
                    });
                    Ok(references)
                })
                .await
                .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        }
        if self.engine_tree_matches(resolved).await? {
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
        self.lanes
            .read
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
        let mut route = Box::pin(self.global.callee_route(
            &configuration,
            &read_context,
            references.package_callees(),
            deadline.at(),
        ))
        .await;
        let Some(client) = route.client.clone() else {
            references.drop_package_callees();
            return route.service_warnings();
        };
        let asked = Box::pin(callee_declarations(
            &client,
            &configuration.registries,
            references.package_callees(),
        ));
        let named = client
            .answer_by(deadline.at(), "callee declarations", asked)
            .await;
        match named {
            Ok(named) => references.name_package_callees(|callee| named.declaration(callee)),
            Err(error) => {
                route.discard_remote(&error);
                references.drop_package_callees();
            }
        }
        route.service_warnings()
    }

    /// Whether the captured source and configuration still match the publication.
    async fn engine_tree_matches(&self, resolved: &ResolvedWorkspace) -> Result<bool, ToolFailure> {
        self.tree_matches(resolved)
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))
    }

    /// [`Self::engine_tree_matches`], with the error of a comparison that failed. A tree whose
    /// files move under the comparison does not match.
    async fn tree_matches(&self, resolved: &ResolvedWorkspace) -> Result<bool, RiftError> {
        let published = &resolved.published;
        let captured = self.compare_tree(published).await;
        if captured.as_ref().is_err_and(files_moved) {
            return Ok(false);
        }
        let captured = captured.inspect_err(|_error| {
            // Outside a query there is nothing to note it in.
            let _ = TREE_NOTES.try_with(|notes| notes.failed.store(true, Ordering::Relaxed));
        })?;
        // The answer already names the files left out of this publication. A later
        // write to one of them changes none of the files the answer read.
        Ok(captured.is_some_and(|(tree, configuration)| {
            let edit = resolved.documentation_edit.as_deref();
            &configuration == edit.unwrap_or(&published.configuration.file_state)
                && tree.changes().iter().all(|(path, change)| {
                    if edit.is_some()
                        && path.as_str() == rift_core::constants::WORKSPACE_CONFIGURATION_FILE
                    {
                        return true;
                    }
                    change != PathChange::Removed
                        && matches!(
                            published.reads.file_warning(path),
                            Some(rift_index::WorkspaceIndexWarning::Rewritten(_))
                        )
                })
        }))
    }

    /// [`Self::engine_tree_matches`], ended at `deadline` with a failure that names
    /// `operation`: a comparison of a large tree can outlast the request.
    async fn engine_tree_matches_by(
        &self,
        resolved: &ResolvedWorkspace,
        deadline: RequestDeadline,
        operation: &str,
    ) -> Result<bool, ToolFailure> {
        let matches = Box::pin(self.engine_tree_matches(resolved));
        tokio::time::timeout_at(deadline.at(), matches)
            .await
            .unwrap_or_else(|_elapsed| {
                let step = "comparing the files of the project with the index";
                Err(deadline_failure(operation, step, deadline))
            })
    }

    /// Connect a controlled writer to the real search tool and publication gates.
    #[cfg(test)]
    pub(crate) async fn with_test_writer(
        root: &Path,
        bounds: crate::validation::LexicalLaneBounds,
    ) -> Result<
        (
            Self,
            IndexSupervisorContext,
            tokio::sync::mpsc::Receiver<()>,
        ),
        RiftError,
    > {
        let assembled = Self::assemble_with_executor(
            absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            crate::validation::unwatched,
            |store, collection, stop, revision| {
                LexicalLane::spawn_over(store, bounds, collection, stop, revision)
            },
            AssembleOptions {
                owner: rift_protocol::identity::SymbolNamespace::Local,
                storage: None,
                checkout: BuildCheckout::Unversioned,
                history_gate: None,
                lanes: Some(WorkerLanes::isolated(1)),
                sync_configuration: None,
                peers: None,
            },
        )
        .await?;
        Ok((assembled.server, assembled.context, assembled.invalidations))
    }

    #[cfg(test)]
    async fn search_edited_symbol(&self) -> Result<Json<crate::output::QueryOutput>, ToolFailure> {
        let params = serde_json::from_value(serde_json::json!({
            "query": "SELECT ?name { SERVICE :search { ?hit :query 'edited'; :target 'symbol'; :scope 'local'; :symbol ?symbol . ?symbol :name ?name } }"
        })).expect("search request");
        self.search_query(Parameters(params)).await
    }

    #[cfg(test)]
    pub(crate) async fn check_partial_search(
        &self,
        published: &PublishedWorkspace,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let params: SearchParams = serde_json::from_value(serde_json::json!({
            "query":"edited", "target":"symbol", "scope":"local"
        }))?;
        let Err(ToolFailure::Registered(failure, _)) = self.ranking(&params, published).await
        else {
            return Err("a hit in an unfinished index cannot answer the search".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        assert!(failure.to_string().contains("first text index"));
        let answer = Box::pin(self.search_edited_symbol()).await;
        let Err(ToolFailure::Registered(failure, _)) = answer else {
            return Err("public search must refuse an unfinished index".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        assert!(
            failure.to_string().contains("first text index"),
            "{failure}"
        );
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn check_completed_search(
        &self,
        release_discovery: impl FnOnce(),
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut search = Box::pin(self.search_edited_symbol());
        let waiting = self.validation.waiting_for_context.notified();
        tokio::select! {
            _ = &mut search => return Err("completed search bypassed dependency discovery".into()),
            () = waiting => {},
        }
        release_discovery();
        let hits = serde_json::to_value(search.await?.0.result)?;
        let bindings = hits["answer"]["bindings"]
            .as_array()
            .ok_or("missing search bindings")?;
        assert_eq!(bindings.len(), 1, "{hits}");
        assert_eq!(bindings[0]["name"]["value"], "edited", "{hits}");
        Ok(())
    }

    fn first_text_index_pending() -> ToolFailure {
        errors::server::read_unavailable()
            .operation("text search")
            .detail("Rift is still writing the first text index. Retry when indexing finishes.")
            .mcp()
            .tool_failure(wire::ErrorPhase::Read)
    }

    /// Runs the search index for one request against `published` - the exact snapshot the
    /// caller also runs `ReadService::search` against, never a separately resolved one.
    ///
    /// Returns nothing when the store does not hold the captured tree or cannot supply a
    /// connection. The caller waits within the same request deadline. A global scope reads
    /// no project store, and a refused query remains the request's own error.
    async fn ranking(
        &self,
        params: &SearchParams,
        published: &PublishedWorkspace,
    ) -> Result<Option<SearchRanking>, ToolFailure> {
        if params.pattern.is_some() {
            return self.pattern_ranking(params, published).await;
        }
        // A global scope never consults the project store: the project answers no hit,
        // and the package hits come from the global index.
        if params.scope == SearchScope::Global {
            return Ok(Some(SearchRanking::without_store(self.ranking_weights)));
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
        let path = exact_search_path(params);
        let (generation, staged) = self
            .search_rows(published)
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?
            .map_or((None, false), |(read, staged)| (Some(read), staged));
        // A completed batch can already contain matches, but later batches
        // can still change their order and add better matches.
        if staged {
            return Err(Self::first_text_index_pending());
        }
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
            Err(StoreReadFailure::ConnectionUnavailable) => return Ok(None),
            Err(StoreReadFailure::Refused(refusal)) => return refusal.fail(),
        };
        // A matched store ranks whatever the lane holds; any other answer ranks nothing
        // while a commit is held, running, or owed, and the record says which.
        if !matches!(searched, RevisionScoped::Matched(_)) {
            commit.record_unranked(tree_revision);
        }
        Ok(ranking_of(searched, self.ranking_weights))
    }

    async fn search_rows(
        &self,
        published: &PublishedWorkspace,
    ) -> Result<Option<(RepositoryRead, bool)>, RiftError> {
        if !self.lexical.whole_unwritten() {
            return Ok(self
                .repository_read(published)
                .await?
                .map(|read| (read, false)));
        }
        let policy = crate::validation::derivation_revision(
            &rift_analysis::analyzer_revision().0,
            &published.configuration,
        );
        let visibility = published.configuration.source_visibility();
        let reads = Arc::clone(&published.reads);
        self.lanes
            .read
            .run("select edited search rows", move || {
                Ok(reads
                    .workspace_index()
                    .repository_search(&policy)?
                    .map(|(read, staged)| (read.selecting(&visibility), staged)))
            })
            .await
    }

    async fn repository_read(
        &self,
        published: &PublishedWorkspace,
    ) -> Result<Option<RepositoryRead>, RiftError> {
        let policy = crate::validation::derivation_revision(
            &rift_analysis::analyzer_revision().0,
            &published.configuration,
        );
        let visibility = published.configuration.source_visibility();
        let reads = Arc::clone(&published.reads);
        self.lanes
            .read
            .run("select repository generation", move || {
                Ok(reads
                    .repository_generation(&policy)?
                    .map(|read| read.selecting(&visibility)))
            })
            .await
    }

    /// The files the trigram index selects for one `pattern` request against `published`,
    /// under the `[search]` pattern bounds.
    ///
    /// A pattern without a prefilter verifies every held file, and so does every pattern
    /// while a write of the whole tree runs or is owed: `published` holds the text of each
    /// file, an edited one included, and that write can outlast the read deadline. A store
    /// that has not indexed the captured tree leaves the caller waiting within the read
    /// deadline otherwise. A global scope reads no project store.
    async fn pattern_ranking(
        &self,
        params: &SearchParams,
        published: &PublishedWorkspace,
    ) -> Result<Option<SearchRanking>, ToolFailure> {
        let answer = StoreAnswer::identifier_only().with_pattern_bounds(self.pattern_bounds);
        // An exact path can be verified directly against the held text.
        if params.scope == SearchScope::Global || exact_search_path(params).is_some() {
            return Ok(Some(SearchRanking::unranked(answer)));
        }
        let index = &self.search_index;
        let Ok(Some(pattern)) = rift_server::accepted_pattern(params, self.pattern_bounds) else {
            return Ok(Some(SearchRanking::unranked(answer)));
        };
        let Some(prefilter) = pattern.prefilter().cloned() else {
            return Ok(Some(SearchRanking::unranked(answer)));
        };
        if self.lexical.whole_unwritten() {
            return Ok(Some(SearchRanking::unranked(answer)));
        }
        let line_bound = pattern.is_line_bound();
        let tree_revision = published.reads.tree_revision();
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
                        .lanes
                        .read
                        .run("repository trigram query", move || {
                            view.pattern_candidates(&prefilter, line_bound)
                        })
                        .await
                        .map(RevisionScoped::Matched);
                }
                index
                    .pattern_candidates(tree_revision, &prefilter, line_bound)
                    .await
            }
        )
        .await;
        let selected = match scoped.map_err(StoreReadFailure::from) {
            Ok(RevisionScoped::Matched(candidates)) if candidates.unindexed().is_none() => {
                Some(candidates)
            }
            Ok(
                RevisionScoped::Matched(_)
                | RevisionScoped::OtherRevision(_)
                | RevisionScoped::NoRevision,
            )
            | Err(StoreReadFailure::ConnectionUnavailable) => None,
            Err(StoreReadFailure::Refused(refusal)) => return refusal.fail(),
        };
        Ok(selected
            .map(|candidates| SearchRanking::unranked(answer.with_pattern_candidates(candidates))))
    }

    /// Every store match for `tree_revision` in both query phases.
    ///
    /// The broad phase runs whenever the query has one. Its matches follow precise
    /// matches in the fused order.
    async fn read_store(
        &self,
        index: &SearchIndex,
        tree_revision: &str,
        query: &ParsedQuery,
        (path, history): (Option<&rift_core::ProjectPath>, HistoryRead),
        generation: Option<&RepositoryRead>,
    ) -> Result<RevisionScoped<PhasedRanking>, StoreReadFailure> {
        // History rows are read on a second connection of the same generation, at the same
        // time as the current reads. Both run on the read lane, so no reader
        // is added.
        let history = async {
            let (HistoryRead::Kept, Some(view)) = (history, generation.cloned()) else {
                return Ok(None);
            };
            let asked = query.clone();
            let path = path.cloned();
            self.lanes
                .read
                .run("repository history query", move || {
                    let Some(snapshot) = view.second()? else {
                        return Ok(None);
                    };
                    let rows =
                        snapshot.search_history(&asked, QueryPhase::Precise, path.as_ref())?;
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
        let broad = if query.has_broad_phase() {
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
                RevisionScoped::Matched(broad) => broad.into_inputs(),
                RevisionScoped::OtherRevision(stored) => {
                    return Ok(RevisionScoped::OtherRevision(stored));
                }
                RevisionScoped::NoRevision => return Ok(RevisionScoped::NoRevision),
            }
        } else {
            Vec::new()
        };
        let file_rows = self
            .file_rows(index, tree_revision, query, generation)
            .await?;
        Ok(RevisionScoped::Matched(PhasedRanking {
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
                .lanes
                .read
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
    /// byte length, how many members the parser parsed, and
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
            "ranking the full-text store for one query phase"
        );
        if let Some(view) = generation.cloned() {
            let asked = query.clone();
            let path = path.cloned();
            let lexical = self
                .lanes
                .read
                .run("repository lexical query", move || {
                    view.search_lexical(&asked, phase, path.as_ref())
                })
                .await
                .map_err(StoreReadFailure::from)?;
            return Ok(RevisionScoped::Matched(SearchIndex::rank_with_lexical(
                query, lexical,
            )));
        }
        index
            .rank_with_path(tree_revision, query, phase, path)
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

    /// Runs one read against the snapshot of the `files` Git keeps.
    ///
    /// The snapshot is prepared from Git objects and shared across requests,
    /// under the same `[source]` policy and bounds as the current
    /// one; `[providers.history] enabled = false` refuses it. It holds the documentation
    /// `documentation` names.
    async fn read_at<Answer>(
        &self,
        (files, documentation): (
            rift_server::SourceStateSelection,
            rift_index::SnapshotDocumentation,
        ),
        operation: impl FnOnce(
            &ReadService,
            &CancellationToken,
            RequestDeadline,
        ) -> Result<Answer, RiftError>
        + Send
        + 'static,
    ) -> Result<Json<Answer>, ToolFailure>
    where
        Answer: Send + 'static,
    {
        let read = match documentation {
            rift_index::SnapshotDocumentation::LeftOut => StoreRead::Code,
            rift_index::SnapshotDocumentation::Collected => StoreRead::Unread,
        };
        let deadline = self.request_deadline().await;
        let resolved = self.workspace_for_files(&files, deadline, read).await?;
        let reads = self
            .source_state_snapshot(&resolved, files, documentation)
            .await?;
        let deadline = self.request_deadline().await;
        self.lanes
            .read
            .run_while_awaited("revision workspace read", move |ended| {
                operation(&reads, ended, deadline)
            })
            .await
            .map(Json)
            .map_err(candidates::read_failure)
    }

    /// Reads the Git state of a local source address without collecting documentation.
    async fn read_in_source_state<Answer>(
        &self,
        selection: rift_server::SourceStateSelection,
        operation: impl FnOnce(
            &ReadService,
            &CancellationToken,
            RequestDeadline,
        ) -> Result<Answer, RiftError>
        + Send
        + 'static,
    ) -> Result<Json<Answer>, ToolFailure>
    where
        Answer: Send + 'static,
    {
        self.read_at(
            (selection, rift_index::SnapshotDocumentation::LeftOut),
            operation,
        )
        .await
    }

    /// The snapshot of the Git state `selection` names: the one this answer holds, else for
    /// a commit the one another answer holds, else one built now. An answer holds one
    /// snapshot at a time, because a request can name many commits. The snapshot holds at
    /// least the documentation asked for.
    async fn source_state_snapshot(
        &self,
        resolved: &ResolvedWorkspace,
        selection: rift_server::SourceStateSelection,
        documentation: rift_index::SnapshotDocumentation,
    ) -> Result<Arc<ReadService>, ToolFailure> {
        let Ok(answer) = SOURCE_STATE.try_with(Arc::clone) else {
            let snapshot = self
                .commit_snapshot(resolved, selection, documentation)
                .await?;
            return self.snapshot_reads(&snapshot).await;
        };
        let mut held = answer.lock().await;
        if let Some(state) = held.as_ref().filter(|state| {
            state.root == self.root
                && state.selection == selection
                && state.snapshot.configuration == resolved.published.configuration.file_state
                && state.snapshot.documentation.serves(documentation)
        }) {
            return self.snapshot_reads(&state.snapshot).await;
        }
        // The state held may be the same commit under another name, so it goes after the search.
        let snapshot = self
            .commit_snapshot(resolved, selection.clone(), documentation)
            .await?;
        *held = None;
        let reads = self.snapshot_reads(&snapshot).await?;
        *held = Some(HeldSourceState {
            root: self.root.clone(),
            selection,
            snapshot,
        });
        Ok(reads)
    }

    /// Resolve a branch and read the index identity on the same worker that
    /// checks that the repository still belongs to this server.
    async fn resolve_source_state(
        &self,
        mut selection: rift_server::SourceStateSelection,
    ) -> Result<
        (
            rift_server::SourceStateSelection,
            commit_reads::SourceStateKey,
        ),
        ToolFailure,
    > {
        let root = self.root.clone();
        let check = self.workspace_check();
        self.lanes
            .read
            .run_while_awaited("revision resolution", move |_| {
                check()?;
                if let Some(revision) = selection.revision.take() {
                    selection.revision = Some(ReadService::commit_of(&root, &revision)?);
                }
                let staged = commit_reads::source_key(&root, &selection);
                check()?;
                Ok((selection, staged))
            })
            .await
            .map_err(candidates::read_failure)
    }

    /// The shared preparation of a resolved commit, staged index or child checkout.
    /// Git object ids and index stat records identify the selected files.
    async fn commit_snapshot(
        &self,
        resolved: &ResolvedWorkspace,
        selection: rift_server::SourceStateSelection,
        documentation: rift_index::SnapshotDocumentation,
    ) -> Result<Arc<CommitSnapshot>, ToolFailure> {
        let rules = self.revision_read(&resolved.published)?;
        let (selection, staged) = self.resolve_source_state(selection).await?;
        let policy = self.validation.commit_policy.load(Ordering::SeqCst);
        let wanted = || CommitSnapshot {
            source_key: staged.clone(),
            selection: selection.clone(),
            policy,
            configuration: resolved.published.configuration.file_state.clone(),
            documentation,
            store: std::sync::Weak::new(),
            memory_probe: None,
            reads: std::sync::OnceLock::new(),
            changed: tokio::sync::Notify::new(),
            files: Arc::default(),
            readers: Arc::default(),
            build: std::sync::Mutex::new(None),
            started: std::sync::atomic::AtomicBool::new(false),
        };
        if selection.revision.is_some()
            && !selection.cached
            && selection.submodule.is_none()
            && matches!(documentation, rift_index::SnapshotDocumentation::LeftOut)
        {
            let snapshot = self.commit_snapshots.memory(self, resolved, wanted());
            let Some(probe) = &snapshot.memory_probe else {
                return Ok(snapshot);
            };
            let found = Box::pin(
                probe.get_or_try_init(|| self.read_commit_in_memory(resolved, &snapshot, rules)),
            )
            .await?;
            if *found {
                return Ok(snapshot);
            }
        }
        self.commit_snapshots.shared(self, resolved, wanted())
    }

    /// The first reader of the resolved commit tries the published index.
    /// If it leaves before finishing, another reader can take over.
    async fn read_commit_in_memory(
        &self,
        resolved: &ResolvedWorkspace,
        snapshot: &CommitSnapshot,
        rules: RevisionRead,
    ) -> Result<bool, ToolFailure> {
        let current = Arc::clone(&resolved.published.reads);
        let selected = snapshot.selection.clone();
        let check = self.workspace_check();
        let held = self
            .lanes
            .read
            .run_while_awaited("commit in memory", move |reader| {
                check()?;
                let reads = current.at_commit_in_memory(
                    &selected,
                    rules.limits,
                    &rules.visibility,
                    (&rules.text_inclusion, &rules.languages),
                    rules.history,
                    &|| reader.is_cancelled(),
                )?;
                check()?;
                Ok(reads)
            })
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?;
        let Some(reads) = held else {
            return Ok(false);
        };
        #[cfg(test)]
        SOURCE_STATE_BUILDS.set(SOURCE_STATE_BUILDS.get() + 1);
        if let Some(history) = &self.history {
            reads.attach_history_store(history.stored());
        }
        let _ = snapshot.reads.set(Ok(Arc::new(reads)));
        Ok(true)
    }

    /// Waits for the shared preparation until this request's readiness deadline.
    async fn snapshot_reads(
        &self,
        snapshot: &Arc<CommitSnapshot>,
    ) -> Result<Arc<ReadService>, ToolFailure> {
        let deadline = self.request_deadline().await;
        if snapshot.reads.get().is_none() {
            let _ = REQUEST_TIME.try_with(|time| time.preparing.set(Some(Arc::clone(snapshot))));
        }
        let reads = snapshot.wait(deadline.at()).await?;
        let _ = REQUEST_TIME.try_with(|time| {
            time.preparing.take();
            time.start_tool();
        });
        Ok(reads)
    }

    fn build_source_state(
        &self,
        resolved: &ResolvedWorkspace,
        selection: rift_server::SourceStateSelection,
        documentation: rift_index::SnapshotDocumentation,
        (files, readers): (
            Arc<std::sync::atomic::AtomicUsize>,
            Arc<std::sync::atomic::AtomicUsize>,
        ),
        position: u64,
        staged: commit_reads::SourceStateKey,
    ) -> Result<commit_reads::CommitBuild, ToolFailure> {
        #[cfg(test)]
        SOURCE_STATE_BUILDS.set(SOURCE_STATE_BUILDS.get() + 1);
        let RevisionRead {
            root,
            limits,
            visibility,
            text_inclusion,
            languages,
            history,
        } = self.revision_read(&resolved.published)?;
        let stored = self.history.as_ref().map(|lane| lane.stored().clone());
        let cache = self.lanes.content_cache();
        let publication = Arc::clone(&resolved.published.reads);
        let configuration = resolved.published.configuration.file_state.clone();
        let memory = Arc::clone(&self.lanes.memory);
        let lane = self.lanes.read.clone();
        let stopping = self.validation.cancellation.clone();
        let policy = Arc::clone(&self.validation.commit_policy);
        let check = self.workspace_check();
        let turn = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let borrowed = Arc::clone(&turn);
        let cancellation = stopping.clone();
        // The selected publication stays held until its preparation ends.
        let job: commit_reads::CommitBuild = Box::pin(async move {
            check()?;
            let cancelled = || stopping.is_cancelled() || policy.load(Ordering::SeqCst) != position;
            if stopping.is_cancelled() {
                return errors::server::read_cancelled().fail();
            }
            if cancelled()
                || configuration_file_state(&root) != configuration
                || commit_reads::source_key(&root, &selection) != staged
            {
                return Err(commit_reads::selection_changed());
            }
            let held = match documentation {
                rift_index::SnapshotDocumentation::LeftOut => publication.at_commit_in_memory(
                    &selection,
                    limits,
                    &visibility,
                    (&text_inclusion, &languages),
                    history.clone(),
                    &cancelled,
                )?,
                rift_index::SnapshotDocumentation::Collected => None,
            };
            let reads = if let Some(held) = held {
                Ok(held)
            } else {
                let listing = memory.listing();
                ReadService::source_state_in_turns(
                    (&root, rift_protocol::identity::SymbolNamespace::Local),
                    &selection,
                    limits,
                    &visibility,
                    (&text_inclusion, &languages),
                    history,
                    (cache, documentation),
                    (&cancelled, &|| {
                        files.fetch_add(1, Ordering::Relaxed);
                    }),
                    (&|bytes| listing(bytes, 0), &|| {
                        borrowed.load(Ordering::Relaxed)
                    }),
                )
                .await
            };
            let reads = match reads {
                Err(_)
                    if !stopping.is_cancelled()
                        && (cancelled()
                            || configuration_file_state(&root) != configuration
                            || commit_reads::source_key(&root, &selection) != staged) =>
                {
                    return Err(commit_reads::selection_changed());
                }
                result => result?,
            };
            if stopping.is_cancelled() {
                return errors::server::read_cancelled().fail();
            }
            check()?;
            if cancelled()
                || !root.is_dir()
                || configuration_file_state(&root) != configuration
                || commit_reads::source_key(&root, &selection) != staged
            {
                return Err(commit_reads::selection_changed());
            }
            if let Some(stored) = &stored {
                reads.attach_history_store(stored);
            }
            Ok(Arc::new(reads))
        });
        Ok(Box::pin(async move {
            lane.revision(cancellation, readers, turn, job).await
        }))
    }

    fn revision_configuration(
        published: &PublishedWorkspace,
    ) -> Result<rift_protocol::configuration::WorkspaceConfiguration, ToolFailure> {
        let configuration = published
            .configuration
            .accepted_for_tool(wire::ErrorPhase::Read)?;
        rift_server::require_history(&configuration).map_err(candidates::read_failure)?;
        Ok(configuration)
    }

    /// The workspace policy one read of committed source applies, derived once from the
    /// accepted configuration: the served root, the index bounds, the `[source]` matcher,
    /// the `[search.text]` selection, the configured language entries, and the
    /// `[providers.history]` table a served snapshot carries forward.
    ///
    /// Committed source is what `[providers.history]` gates, so a workspace that turns the
    /// table off refuses here, before any revision is resolved.
    fn revision_read(&self, published: &PublishedWorkspace) -> Result<RevisionRead, ToolFailure> {
        let configuration = Self::revision_configuration(published)?;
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
    /// gate every request passes. Search resolves the publication
    /// itself first, so the lexical tier's revision check and the identifier read it merges
    /// into can never straddle two different snapshots.
    async fn current_tree_read<Answer>(
        &self,
        resolved: &ResolvedWorkspace,
        operation: impl FnOnce(&ReadService) -> Result<Answer, RiftError> + Send + 'static,
    ) -> Result<Json<Answer>, ToolFailure>
    where
        Answer: Send + 'static,
    {
        Box::pin(self.awaited_tree_read(resolved, move |reads, _| operation(reads))).await
    }

    /// Runs one read as [`Self::current_tree_read`] does. The token `operation` receives
    /// fires when the caller stops waiting for the answer.
    async fn awaited_tree_read<Answer>(
        &self,
        resolved: &ResolvedWorkspace,
        operation: impl FnOnce(&ReadService, &CancellationToken) -> Result<Answer, RiftError>
        + Send
        + 'static,
    ) -> Result<Json<Answer>, ToolFailure>
    where
        Answer: Send + 'static,
    {
        self.awaited_tree_operation(resolved, operation)
            .await
            .map(Json)
    }

    /// Runs one step on the pinned tree. Only the completed read carries warnings.
    async fn awaited_tree_operation<Answer: Send + 'static>(
        &self,
        resolved: &ResolvedWorkspace,
        operation: impl FnOnce(&ReadService, &CancellationToken) -> Result<Answer, RiftError>
        + Send
        + 'static,
    ) -> Result<Answer, ToolFailure> {
        resolved
            .published
            .configuration
            .accepted_for_tool(wire::ErrorPhase::Read)?;
        let reads = Arc::clone(&resolved.published.reads);
        if let Some(history) = &self.history {
            reads.attach_history_store(history.stored());
        }
        self.lanes
            .read
            .run_while_awaited("current workspace read", move |awaited| {
                operation(&reads, awaited)
            })
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))
    }

    /// Resolves the publication one search attempt reads.
    async fn search_workspace(
        &self,
        params: &SearchParams,
        deadline: RequestDeadline,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let read = StoreRead::searches(std::iter::once(params));
        let resolved = self
            .published_workspace(wire::ErrorPhase::Read, deadline, read)
            .await?;
        self.with_search_context(resolved, params, deadline).await
    }

    /// Only outgoing walks and searches that can reach packages need the context.
    async fn with_search_context(
        &self,
        resolved: ResolvedWorkspace,
        params: &SearchParams,
        deadline: RequestDeadline,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let outgoing = params
            .traversal
            .as_ref()
            .is_some_and(|traversal| traversal.direction == TraversalDirection::Out);
        let packages = !params.scope.is_project()
            && (params.pattern.is_some()
                || (params.target != rift_protocol::read::SearchParamsTarget::File
                    && params.query.is_some()))
            && resolved
                .published
                .configuration
                .global_configuration()
                .enabled;
        if packages || outgoing {
            self.with_known_dependency_context(resolved, deadline).await
        } else {
            Ok(resolved)
        }
    }

    /// The tool clock keeps running while the reader works, including when
    /// the request has to validate a replacement publication.
    async fn with_known_dependency_context(
        &self,
        mut resolved: ResolvedWorkspace,
        deadline: RequestDeadline,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        use rift_server::DependencyContextState;
        let unavailable = |detail: String| {
            errors::server::read_unavailable()
                .operation("dependency context")
                .detail(detail)
                .mcp()
                .tool_failure(wire::ErrorPhase::Read)
        };
        loop {
            let reads = &resolved.published.reads;
            match reads.dependency_context_state() {
                DependencyContextState::Known => return Ok(resolved),
                DependencyContextState::Failed(reason) => {
                    return Err(unavailable(format!(
                        "{reason}. Fix the reported problem and retry after updating the dependency files."
                    )));
                }
                DependencyContextState::Pending => {}
            }
            #[cfg(test)]
            self.validation.waiting_for_context.notify_waiters();
            let _ = REQUEST_TIME.try_with(|time| {
                time.unfinished
                    .set(Some(Unfinished::Dependencies(Arc::clone(reads))));
            });
            let next = tokio::time::timeout_at(deadline.at(), async {
                loop {
                    let changed = self.validation.changed.notified();
                    tokio::pin!(changed);
                    changed.as_mut().enable();
                    let current = Arc::clone(&read_published(&self.published).await.current);
                    if !Arc::ptr_eq(&current, &resolved.published) {
                        return current;
                    }
                    changed.await;
                }
            })
            .await;
            if !deadline.is_spent() {
                let _ = REQUEST_TIME.try_with(|time| time.unfinished.take());
            }
            let current = next.map_err(|_| unavailable(format!(
                "Rift is still reading the dependency context after {}ms. {} Retry when package discovery finishes.",
                deadline.waited().as_millis(), reads.version_command_status()
            )))?;
            if std::ptr::eq(current.reads.workspace_index(), reads.workspace_index())
                && current.configuration.file_state == resolved.published.configuration.file_state
            {
                resolved.published = current;
            } else {
                // A shared answer may already contain edges from the previous tree.
                let _ =
                    ANSWER_READS.try_with(|answer| answer.replaced.store(true, Ordering::Relaxed));
                resolved = self
                    .current_workspace(wire::ErrorPhase::Read, deadline, resolved.read)
                    .await?;
            }
        }
    }

    async fn current_workspace(
        &self,
        phase: wire::ErrorPhase,
        deadline: RequestDeadline,
        read: StoreRead,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let resolved = Box::pin(self.wait_for_publication(phase, deadline, read)).await?;
        if let Some(refusal) = &resolved.current_tree_refusal {
            return refusal.as_ref().mcp().tool_failure(phase).fail();
        }
        Ok(resolved)
    }

    /// Returns one atomically published index and configuration policy.
    ///
    /// The first wait ends at the index deadline. Later waits share the time
    /// of the tool, including any wait for a language engine.
    ///
    /// The reads of the published tree alone that [`Self::under_one_deadline`] runs together
    /// all take the publication the first of them resolved.
    async fn published_workspace(
        &self,
        phase: wire::ErrorPhase,
        deadline: RequestDeadline,
        read: StoreRead,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let resolved = self.published_for_answer(phase, deadline, read).await?;
        let _ = REQUEST_TIME.try_with(RequestTime::start_tool);
        if let Some(refusal) = &resolved.current_tree_refusal {
            return refusal.as_ref().mcp().tool_failure(phase).fail();
        }
        Ok(resolved)
    }

    /// The publication this answer shares, including a refusal of its current files.
    /// A staged read uses its policy. A current read raises the refusal before answering.
    async fn published_for_answer(
        &self,
        phase: wire::ErrorPhase,
        deadline: RequestDeadline,
        read: StoreRead,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        if let Some(selected) = request_plan::publication_for(&self.root) {
            return self.pinned_publication(selected, read, deadline).await;
        }
        let shares = read.stores() == StoreRead::Unread;
        if shares
            && let Ok(Some(held)) = ANSWER_READS.try_with(|reads| reads.publication.get().cloned())
        {
            return Ok(held);
        }
        // The reconciliation future is large; boxing it keeps every caller's future small.
        // A revision read still needs its Git snapshot before the tool can start.
        let resolved = Box::pin(self.wait_for_publication(phase, deadline, read)).await?;
        if shares
            && let Ok(held) = ANSWER_READS
                .try_with(|reads| reads.publication.get_or_init(|| resolved.clone()).clone())
        {
            return Ok(held);
        }
        Ok(resolved)
    }

    /// The publication once preparation has landed and the stores hold what `read` names,
    /// within the caller's one read deadline.
    ///
    /// Each wake-up compares the tree again. A query that does so after its searches too keeps
    /// the publication that matched, for as long as [`Self::unmoved_since`] finds it unmoved,
    /// and waits for the stores alone.
    async fn prepared_workspace(
        &self,
        phase: wire::ErrorPhase,
        progress_of_read: &mut ReadProgress,
        read: StoreRead,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let progress = (read == StoreRead::History)
            .then(|| self.history.as_ref().map(|lane| lane.stored().progress()))
            .flatten();
        // The fill pauses for no rebuild while this read waits for it.
        let _awaited = (read == StoreRead::History)
            .then(|| self.history.as_ref().map(HistoryLane::awaited))
            .flatten();
        let compared_later = compared_later(read.stores());
        let mut matched: Option<MatchedTree> = None;
        loop {
            let history_changed = progress.as_ref().map(|progress| progress.changed());
            let changed = self.validation.changed.notified();
            let landed = self.lexical.landed();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.preparation_runs().await {
                let mut resolved = match self.unmoved_since(matched.as_ref()).await {
                    Some(resolved) => resolved,
                    None => {
                        self.reconcile_workspace(phase, progress_of_read, read)
                            .await?
                    }
                };
                if resolved.published.preparation.is_none() {
                    if self.stores_ready(&mut resolved, read.stores()).await {
                        return Ok(resolved);
                    }
                    progress_of_read.waiting_for_rows = compared_later;
                    if compared_later && resolved.current_tree_refusal.is_none() {
                        matched = Some(MatchedTree::of(&resolved));
                    }
                }
            }
            #[cfg(test)]
            if self.preparation_runs().await {
                self.waiting_for_preparation.notify_one();
            }
            tokio::select! {
                // A cancelled store probe has no later write to wake this reader.
                () = crate::blocking::request_ended() => {
                    return Err(errors::server::read_cancelled().error().mcp().tool_failure(phase));
                }
                () = changed => {},
                () = landed => {},
                () = async {
                    match history_changed {
                        Some(changed) => changed.await,
                        None => std::future::pending::<()>().await,
                    }
                } => {},
            }
        }
    }

    /// The published workspace, while it serves the index and the configuration an earlier
    /// capture found equal to the tree and nothing was observed since it was built.
    ///
    /// A late report of an edit the index already holds publishes that index once more, under
    /// a publication of its own.
    async fn unmoved_since(&self, matched: Option<&MatchedTree>) -> Option<ResolvedWorkspace> {
        let matched = matched?;
        let current = Arc::clone(&read_published(&self.published).await.current);
        let unmoved = matched.is_served_by(&current)
            && self.validation.observed_epoch() == current.epoch
            && !self.validation.watch_failed.load(Ordering::Acquire);
        unmoved.then(|| ResolvedWorkspace::current(current, matched.capture_elapsed))
    }

    /// Whether the stores hold what `read` names for `published`.
    ///
    /// A read of the published tree alone waits for no search row, not even one a failed
    /// write owes: the publication holds every fact it answers with. A read of file text
    /// waits for the rows of an edit, which land soon, and for no write of the whole tree.
    async fn stores_ready(&self, resolved: &mut ResolvedWorkspace, read: StoreRead) -> bool {
        let published = &resolved.published;
        if read == StoreRead::Unread || (read == StoreRead::Text && self.lexical.whole_unwritten())
        {
            return true;
        }
        if read == StoreRead::Rows
            && self.lexical.whole_unwritten()
            && matches!(self.search_rows(published).await, Ok(Some((_, true))))
        {
            resolved.staged_search_rows = true;
            return true;
        }
        let revision = published.reads.tree_revision();
        let state = self.lexical.commit_report(revision).state;
        if state != LexicalCommitState::Settled || !self.lexical.trigrams_ready() {
            return false;
        }
        let ready = loop {
            let ready = match self.repository_read(published).await {
                Ok(Some(_generation)) => Ok(true),
                Ok(None) => self
                    .search_index
                    .tree_revision()
                    .await
                    .map(|stored| stored.as_deref() == Some(revision)),
                Err(error) => Err(error),
            };
            if let Err(error) = &ready
                && is_connection_unavailable(error)
            {
                continue;
            }
            break ready;
        };
        match ready {
            Ok(true) => read != StoreRead::History || self.history_ready(&published.reads).await,
            Ok(false) => false,
            Err(error) => {
                rift_tracing::warn!(
                    component = "search",
                    operation = "index.readiness",
                    %error,
                    "the lexical store did not report its published tree"
                );
                false
            }
        }
    }

    /// Reads the fill state on the read lane.
    async fn history_ready(&self, reads: &ReadService) -> bool {
        let Some(history) = &self.history else {
            return true;
        };
        let stored = history.stored().clone();
        let root = reads.workspace_index().root().to_owned();
        match self
            .lanes
            .read
            .run("history readiness", move || stored.ready(&root))
            .await
        {
            Ok(settled) => settled,
            Err(error) => {
                rift_tracing::warn!(component = "history", operation = "index.readiness", %error,
                    "history readiness could not be read");
                false
            }
        }
    }

    /// Whether the publication is a preparation still under way. A failed preparation, a
    /// failed watcher, or a stopped supervisor is no preparation under way: the
    /// reconciliation reports it.
    pub(crate) async fn preparation_runs(&self) -> bool {
        use std::sync::atomic::Ordering;

        let (current, failure) = read_published(&self.published).await.snapshot();
        current.preparation.is_some()
            && failure.is_none()
            && !self.validation.watch_failed.load(Ordering::Acquire)
            && self.validation.supervisor_running.load(Ordering::Acquire)
    }

    /// Admission can precede a worker by a whole queue. Check the directory
    /// and repository both before opening files and before returning their data.
    fn workspace_check(&self) -> impl Fn() -> Result<(), RiftError> + Send + Sync + use<> {
        let root = self.root.clone();
        let workspace = self.validation.workspace.get().cloned();
        move || workspace.as_ref().map_or(Ok(()), |held| held.check(&root))
    }

    /// A direct read can start as soon as the settings are known.
    async fn revision_workspace(
        &self,
        deadline: RequestDeadline,
        read: StoreRead,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let workspace = self.revision_for_snapshot(deadline, read).await?;
        let _ = REQUEST_TIME.try_with(RequestTime::start_tool);
        Ok(workspace)
    }

    /// The settings and any history requested are only part of readiness.
    /// For an indexed revision, `snapshot_reads` starts the tool clock once
    /// the selected commit is available.
    async fn revision_for_snapshot(
        &self,
        deadline: RequestDeadline,
        read: StoreRead,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let published = if read == StoreRead::History {
            let _awaited = self.history.as_ref().map(HistoryLane::awaited);
            self.history_publication(deadline).await?
        } else {
            let published = self.commit_publication().await?;
            self.supervise().await;
            published
        };
        Ok(ResolvedWorkspace::current(published, Duration::ZERO))
    }

    async fn workspace_for_files(
        &self,
        files: &rift_server::SourceStateSelection,
        deadline: RequestDeadline,
        read: StoreRead,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        if files.revision.is_some() && !files.cached {
            self.revision_for_snapshot(deadline, read).await
        } else {
            self.published_for_answer(wire::ErrorPhase::Read, deadline, read)
                .await
        }
    }

    async fn comparison_workspace(
        &self,
        change: &rift_protocol::change::ChangeSelection,
        deadline: RequestDeadline,
    ) -> Result<
        (
            ResolvedWorkspace,
            Option<rift_server::AwaitedCommit>,
            OtherCheckouts,
        ),
        ToolFailure,
    > {
        if two_commits(change) {
            let resolved = self
                .revision_for_snapshot(deadline, StoreRead::Unread)
                .await?;
            // Discover the commit under the index deadline, as for live
            // comparisons. The reply budget still covers waiting for its tree.
            let awaited = self.await_compared_commit(change).await?;
            let _ = REQUEST_TIME.try_with(RequestTime::start_tool);
            return Ok((resolved, awaited, OtherCheckouts::default()));
        }
        let awaited = self.await_compared_commit(change).await?;
        let others = self.compared_checkouts(change, deadline).await?;
        let resolved = self
            .published_for_revisions(wire::ErrorPhase::Read, deadline, StoreRead::Unread)
            .await?;
        Ok((resolved, awaited, others))
    }

    /// A read that needs the checkout waits until its index is prepared and
    /// current, and the stores hold what `read` names. Once `deadline` ends it fails with
    /// `read_unavailable`, whose detail reports the indexing progress the CLI shows. A read
    /// never answers from a preparation under way.
    async fn published_for_revisions(
        &self,
        phase: wire::ErrorPhase,
        deadline: RequestDeadline,
        read: StoreRead,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let resolved = self.wait_for_publication(phase, deadline, read).await?;
        let _ = REQUEST_TIME.try_with(RequestTime::start_tool);
        Ok(resolved)
    }

    /// A comparison reads its other checkouts here before waiting for the
    /// serving workspace. None of those publications alone starts the tool.
    async fn wait_for_publication(
        &self,
        phase: wire::ErrorPhase,
        deadline: RequestDeadline,
        read: StoreRead,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        // Held until the read answers: a rebuild registered meanwhile is asked for too.
        let _waiting = self.lanes.gate.request_waiting(&self.root);
        self.supervise().await;
        let mut progress_of_read = ReadProgress::default();
        // The preparation wait is large; boxing it keeps every caller's future small.
        match tokio::time::timeout_at(
            deadline.at(),
            Box::pin(self.prepared_workspace(phase, &mut progress_of_read, read)),
        )
        .await
        {
            Ok(result) => result.map(|mut resolved| {
                resolved.read = read;
                resolved
            }),
            Err(_elapsed) => Err(self
                .readiness_error_for(deadline, Some(&progress_of_read))
                .await
                .mcp()
                .tool_failure(phase)),
        }
    }

    async fn readiness_failure(
        &self,
        phase: wire::ErrorPhase,
        deadline: RequestDeadline,
    ) -> ToolFailure {
        self.readiness_error(deadline)
            .await
            .mcp()
            .tool_failure(phase)
    }

    async fn readiness_error(&self, deadline: RequestDeadline) -> RiftError {
        self.readiness_error_for(deadline, None).await
    }

    async fn readiness_error_for(
        &self,
        deadline: RequestDeadline,
        progress_of_read: Option<&ReadProgress>,
    ) -> RiftError {
        tokio::time::sleep_until(deadline.at()).await;
        let detail = self
            .readiness_stall(deadline.waited(), progress_of_read)
            .await;
        Self::readiness_error_with_detail(detail)
    }

    fn readiness_error_with_detail(detail: String) -> RiftError {
        rift_tracing::warn!(
            component = "index",
            operation = "index.readiness",
            detail = detail.as_str(),
            "a request spent its whole readiness budget"
        );
        rift_tracing::publish_in_flight("readiness_timeout");
        errors::server::read_unavailable()
            .operation("current workspace read")
            .detail(detail)
            .error()
    }

    /// What the elapsed wait was waiting for, in the words an operator can act
    /// on. While the index works, that is its progress as the CLI shows it.
    ///
    /// "readiness deadline elapsed" alone sends a reader to the timeout, which
    /// is almost never the fault: the epochs say whether the index is behind
    /// the filesystem and by how far, and `rift server logs` holds the rebuild
    /// records that go with them.
    async fn readiness_stall(
        &self,
        timeout: Duration,
        progress_of_read: Option<&ReadProgress>,
    ) -> String {
        if let Ok(Some(snapshot)) = REQUEST_TIME.try_with(|time| time.preparing.take()) {
            return snapshot.progress();
        }
        let current = Arc::clone(&read_published(&self.published).await.current);
        let mut detail = if progress_of_read.is_some_and(|wait| wait.waiting_for_rows) {
            let progress = self
                .index_status()
                .await
                .progress_text(|count| count.to_string());
            format!(
                "{progress}. Waiting for the search store after {}ms",
                timeout.as_millis()
            )
        } else {
            self.readiness_progress(timeout, &current).await
        };
        let moving = progress_of_read
            .into_iter()
            .flat_map(|wait| wait.moving.iter().map(String::as_str));
        if let Some(warning) = moving_files_warning(&current, moving) {
            detail.push_str(". ");
            detail.push_str(&warning);
        }
        detail
    }

    async fn readiness_progress(&self, timeout: Duration, current: &PublishedWorkspace) -> String {
        let waited_ms = timeout.as_millis();
        if self.validation.git_writes().is_some() {
            return format!(
                "a Git command still writes files of this worktree after {waited_ms}ms; resend \
                 the request once it ends"
            );
        }
        let status = self.index_status().await;
        let progress = status.progress_text(|count| count.to_string());
        if status.indexing {
            return format!(
                "the index is still {progress} after {waited_ms}ms (published epoch {}). Resend the request once \
                 indexing finishes",
                current.epoch
            );
        }
        if let Some(detail) = self.history_fill_stall(&progress, timeout) {
            return detail;
        }
        let observed = self.validation.observed_epoch();
        let published = current.epoch;
        if published == observed {
            return format!(
                "{progress}; the index settled at epoch {published}, but workspace validation did not finish \
                 within {waited_ms}ms; read rift server logs for capture and rebuild records"
            );
        }
        format!(
            "{progress}; the index is {behind} filesystem events behind the tree after {waited_ms}ms \
             (published epoch {published}, observed epoch {observed}); read rift server logs for \
             what the index lane did",
            behind = observed.saturating_sub(published)
        )
    }

    fn history_fill_stall(&self, progress: &str, timeout: Duration) -> Option<String> {
        let counts = self.history.as_ref()?.stored().progress().counts();
        let waited_ms = timeout.as_millis();
        match counts {
            None => Some(format!(
                "{progress}; waiting for the history fill plan after {waited_ms}ms"
            )),
            Some(counts) if counts.analyzed() < counts.total() => Some(format!(
                "{progress}; history {}/{} commits analyzed after {waited_ms}ms",
                counts.analyzed(),
                counts.total()
            )),
            Some(_) => None,
        }
    }

    /// The deadline in force for this request, including the reads of a list or query.
    /// A read outside a request waits for the index from now on.
    async fn request_deadline(&self) -> RequestDeadline {
        if let Ok(deadline) = LIST_DEADLINE.try_with(|deadline| *deadline) {
            return deadline.current();
        }
        RequestDeadline::starting(self.readiness_timeout().await)
    }

    /// Runs `read`, the reads one answer is made of, under one deadline and over one
    /// publication they share. A call inside another joins it.
    async fn under_one_deadline<T>(&self, read: impl std::future::Future<Output = T>) -> T {
        if ANSWER_READS.try_with(|_reads| ()).is_ok() {
            return read.await;
        }
        let deadline = self.request_deadline().await;
        let read = ANSWER_READS.scope(AnswerReads::default(), read);
        LIST_DEADLINE.scope(deadline, read).await
    }

    /// Runs `answer` over one publication, and again over the newer one when the tree moved
    /// under the language engines it asked: at most [`INDEX_CAPTURE_ATTEMPTS_MAX`] times in
    /// all, within the one deadline of the request.
    ///
    /// # Errors
    ///
    /// Returns the failure of the answer. When the engines may have read another tree than the
    /// answer, returns why: the tree kept moving, or the deadline ended before it could be
    /// compared. The tree also kept moving when the deadline cuts an attempt short after an
    /// earlier one that answered.
    async fn answered_from_one_tree<T, Answer>(
        &self,
        operation: &str,
        answer: impl Fn() -> Answer,
    ) -> Result<T, ToolFailure>
    where
        Answer: std::future::Future<Output = Result<T, ToolFailure>>,
    {
        let deadline = self.request_deadline().await;
        let mut attempts = 1;
        let mut answered_earlier = false;
        loop {
            let attempt = ANSWER_READS.scope(AnswerReads::default(), async {
                let answered = answer().await;
                let stands = if ANSWER_READS.with(|reads| reads.replaced.load(Ordering::Relaxed)) {
                    Ok(false)
                } else {
                    self.engines_saw_publication(operation, deadline).await
                };
                (answered, stands)
            });
            let (answered, stands) = LIST_DEADLINE.scope(deadline, attempt).await;
            let cut_short = answered.is_err() && answered_earlier && deadline.is_spent();
            match (stands, answered) {
                (Ok(false), answered) if attempts < INDEX_CAPTURE_ATTEMPTS_MAX => {
                    attempts += 1;
                    answered_earlier |= answered.is_ok();
                }
                (Ok(true), answered) if !cut_short => return answered,
                (Err(moved), Ok(_)) => return Err(moved),
                (_, Err(failure)) if !answered_earlier => return Err(failure),
                (Err(_), Err(failure)) if !cut_short => return Err(failure),
                _ => return Err(moving_tree_failure(operation)),
            }
        }
    }

    /// Whether the tree is still the one of the publication the running answer reads, for an
    /// answer that asked a language engine.
    async fn engines_saw_publication(
        &self,
        operation: &str,
        deadline: RequestDeadline,
    ) -> Result<bool, ToolFailure> {
        let asked = ANSWER_READS.try_with(|reads| {
            let asked = reads.asked_engine.load(Ordering::Relaxed);
            reads.publication.get().filter(|_| asked).cloned()
        });
        let Ok(Some(asked)) = asked else {
            return Ok(true);
        };
        self.engine_tree_matches_by(&asked, deadline, operation)
            .await
    }

    /// The `server.timeouts.index` this request's waits are bounded by: the one in force
    /// of the server that holds the workspace. A workspace no server holds yet reads it from
    /// whatever configuration is currently published - stale or
    /// not, since a deadline this call needs before validation can even
    /// begin cannot itself wait on that validation.
    pub(crate) async fn readiness_timeout(&self) -> Duration {
        if let Some(settings) = self.validation.server_settings() {
            return settings.readiness_timeout();
        }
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
                .timeouts
                .index
                .milliseconds(),
            "request readiness budget resolved"
        );
        Duration::from_millis(
            current
                .configuration
                .server_configuration()
                .timeouts
                .index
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
    /// [`Self::rebuild_reaches_capture`]). Every rebuild and capture shares the deadline
    /// of [`Self::published_for_revisions`]. A late watcher report of the same edit
    /// asks for nothing again. A new edit starts another comparison.
    async fn reconcile_workspace(
        &self,
        phase: wire::ErrorPhase,
        progress_of_read: &mut ReadProgress,
        read: StoreRead,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        let mut wait = ReadWait::Capture;
        let mut previous: Option<PreviousCapture> = None;
        let mut attempts = 0;
        loop {
            let (current, rebuild_failure, mut capture) = self
                .compared_publication(phase, wait, progress_of_read, attempts)
                .await?;
            let superseded_seen = capture.superseded_seen;
            let configuration_matches = current.configuration.file_state == capture.configuration;
            progress_of_read.observe_capture(&current, &mut capture.tree);
            if capture.tree.is_current()
                && configuration_matches
                && !self.project_environment_moved(&current, phase).await?
            {
                current.configuration.accepted_for_tool(phase)?;
                return Ok(ResolvedWorkspace::current(current, capture.capture_elapsed));
            }
            if let Some(error) = rebuild_failure {
                current.configuration.accepted_for_tool(phase)?;
                let error = match moving_files_context(&current, capture.tree.changes()) {
                    Some(context) => Arc::new((*error).clone().with(context)),
                    None => error,
                };
                if !current.reads.has_git_repository() {
                    return error.as_ref().mcp().tool_failure(phase).fail();
                }
                let mut resolved = ResolvedWorkspace::current(current, capture.capture_elapsed);
                resolved.current_tree_refusal = Some(error);
                return Ok(resolved);
            }
            let owed_publication = previous.as_ref().filter(|previous| {
                previous.awaits_publication(&current, &capture.tree, &capture.configuration)
            });
            if configuration_matches && let Some(owed) = owed_publication {
                rift_tracing::debug!(
                    component = "index",
                    operation = "index.reconcile",
                    attempts,
                    "request capture still awaits publication"
                );
                wait = ReadWait::rebuild(superseded_seen, owed.requested_epoch);
                continue;
            }
            attempts += 1;
            let captured = (&capture.tree, &capture.configuration);
            let (requested_epoch, named) = self
                .request_rebuild(&current, captured, phase, attempts)
                .await?;
            if read.code_only()
                && !configuration_matches
                && current.preparation.is_none()
                && capture
                    .tree
                    .changes()
                    .paths()
                    .all(|path| path.as_str() == rift_core::constants::WORKSPACE_CONFIGURATION_FILE)
                && !self.project_environment_moved(&current, phase).await?
                && self
                    .only_documentation_changed(&current, &capture.configuration, phase)
                    .await?
            {
                let mut resolved = ResolvedWorkspace::current(current, capture.capture_elapsed);
                resolved.documentation_edit = Some(Arc::new(capture.configuration));
                return Ok(resolved);
            }
            if named
                && read.stores() == StoreRead::Unread
                && current.preparation.is_none()
                && !progress_of_read.moving.is_empty()
            {
                return self
                    .read_while_queued(
                        current,
                        capture.tree.changes().clone(),
                        capture.capture_elapsed,
                        phase,
                    )
                    .await;
            }
            if !configuration_matches && attempts >= INDEX_CAPTURE_ATTEMPTS_MAX {
                return errors::server::read_unavailable()
                    .operation("current workspace read")
                    .detail("workspace changed across bounded reconciliation attempts. Retry when the configuration stops changing.")
                    .mcp().tool_failure(phase).fail();
            }
            wait = if configuration_matches {
                ReadWait::rebuild(superseded_seen, requested_epoch)
            } else {
                ReadWait::Configuration
            };
            previous = Some(PreviousCapture {
                tree: capture.tree,
                configuration: capture.configuration,
                requested_epoch,
            });
        }
    }

    /// Check the entire accepted configuration against the file the request captured.
    async fn only_documentation_changed(
        &self,
        current: &PublishedWorkspace,
        captured: &ConfigurationFileState,
        phase: wire::ErrorPhase,
    ) -> Result<bool, ToolFailure> {
        let root = self.root.clone();
        let accepted = self
            .lanes
            .read
            .run("documentation selection", move || {
                Ok(crate::validation::ConfigurationState::accept(&root))
            })
            .await
            .map_err(|error| error.mcp().tool_failure(phase))?;
        Ok(accepted.file_state == *captured
            && current.configuration.only_documentation_changed(&accepted))
    }

    /// The publication and the tree captured against it.
    ///
    /// A folder or file the packages of the publication were resolved by can be gone, new or
    /// of another kind on disk. The publication then names no difference to rebuild, so the
    /// read waits for the rebuild of the whole workspace it asked for, and captures the tree
    /// against that one. A rebuild that was superseded published nothing new, and the wait goes
    /// on until the deadline of the request.
    ///
    /// Files that move under a capture, as they do while Git changes branches, say nothing yet:
    /// the read captures again after a pause, until that deadline. A publication made while a
    /// Git command still writes can hold files of both its states, so the read waits for the
    /// end of the command first.
    ///
    /// # Errors
    ///
    /// Returns the failure of the capture or of that rebuild, and `read_unavailable` when
    /// such a path still differs after [`INDEX_CAPTURE_ATTEMPTS_MAX`] publications.
    async fn compared_publication(
        &self,
        phase: wire::ErrorPhase,
        mut wait: ReadWait,
        progress_of_read: &mut ReadProgress,
        attempts: usize,
    ) -> Result<
        (
            Arc<PublishedWorkspace>,
            Option<Arc<RiftError>>,
            ReconciliationCapture,
        ),
        ToolFailure,
    > {
        let mut refused = BTreeSet::new();
        while refused.len() < INDEX_CAPTURE_ATTEMPTS_MAX {
            let (current, rebuild_failure) = self.await_current_workspace(phase, wait).await?;
            // After the publication was read: one with a part of the files was noted before.
            if self.validation.git_ended().await {
                wait = ReadWait::Capture;
                continue;
            }
            let superseded_seen = self.validation.superseded_epoch();
            let captured = self
                .reconciliation_capture(&current, phase, attempts, superseded_seen)
                .await;
            if let Err(ToolFailure::Registered(failure, _)) = &captured
                && files_moved(failure.registered())
            {
                rift_tracing::debug!(
                    component = "index",
                    operation = "index.reconcile",
                    error = %failure.registered(),
                    "request capture waits for files that move"
                );
                progress_of_read
                    .moving
                    .extend(self.moving_file(failure.registered()));
                tokio::time::sleep(INDEX_DEBOUNCE).await;
                wait = ReadWait::Capture;
                continue;
            }
            progress_of_read.waiting_for_rows = false;
            if let Some(capture) = captured? {
                return Ok((current, rebuild_failure, capture));
            }
            if let Some(failure) = rebuild_failure {
                return failure.as_ref().mcp().tool_failure(phase).fail();
            }
            refused.insert(current.epoch);
            wait = ReadWait::rebuild(superseded_seen, current.epoch.saturating_add(1));
        }
        build_paths_moved().mcp().tool_failure(phase).fail()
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
        self.lanes
            .read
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
    /// workspace, unless a read's ask for it is still owed, before the read refuses with the
    /// capture's own failure. So does one that finds a moved build path, `None`. Files that
    /// moved under the capture ask for nothing: the next capture names them.
    async fn capture_read(
        &self,
        current: &Arc<PublishedWorkspace>,
        phase: wire::ErrorPhase,
    ) -> Result<Option<(TreeCapture, ConfigurationFileState)>, ToolFailure> {
        let captured = self.compare_tree(current).await.map_err(|error| {
            if error.slug() != errors::server::read_cancelled::SLUG && !files_moved(&error) {
                let _ = self.validation.ask_after_failed_capture(current.epoch);
            }
            error.mcp().tool_failure(phase)
        })?;
        if captured.is_none() {
            self.validation
                .ask_after_failed_capture(current.epoch)
                .map_err(|error| error.mcp().tool_failure(phase))?;
        }
        Ok(captured)
    }

    /// Captures the tree one reconciliation attempt compares with `current`, recording the
    /// capture's elapsed time. Answers `None` as [`Self::capture_read`] does.
    async fn reconciliation_capture(
        &self,
        current: &Arc<PublishedWorkspace>,
        phase: wire::ErrorPhase,
        attempts: usize,
        superseded_seen: u64,
    ) -> Result<Option<ReconciliationCapture>, ToolFailure> {
        let capture_started = tokio::time::Instant::now();
        let Some((tree, configuration)) = self.capture_read(current, phase).await? else {
            return Ok(None);
        };
        let capture_elapsed = capture_started.elapsed();
        rift_tracing::debug!(
            component = "index",
            operation = "index.reconcile",
            attempts,
            published_epoch = current.epoch,
            observed_epoch = self.validation.observed_epoch(),
            superseded_epoch = superseded_seen,
            tree_matches = tree.is_current(),
            configuration_matches = current.configuration.file_state == configuration,
            "request capture compared with publication"
        );
        Ok(Some(ReconciliationCapture {
            tree,
            configuration,
            capture_elapsed,
            superseded_seen,
        }))
    }

    /// Apply captured edits without waiting for the queue. The rebuild still
    /// owes publication and the corresponding search rows.
    async fn read_while_queued(
        &self,
        current: Arc<PublishedWorkspace>,
        changes: PathChanges,
        elapsed: Duration,
        phase: wire::ErrorPhase,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        current.configuration.accepted_for_tool(phase)?;
        let view = self
            .lanes
            .read
            .run_while_awaited("current workspace read", move |awaited| {
                current
                    .for_queued_read(&changes, &|| awaited.is_cancelled())
                    .map_err(|error| match moving_files_context(&current, &changes) {
                        Some(context) => error.with(context),
                        None => error,
                    })
            })
            .await
            .map_err(|error| error.mcp().tool_failure(phase))?;
        Ok(ResolvedWorkspace::current(Arc::new(view), elapsed))
    }

    /// Asks the index supervisor for the rebuild one capture found owed.
    ///
    /// The request names the changed paths when a rebuild naming them reaches what the
    /// capture read, and asks for the whole workspace otherwise. It answers the epoch of the
    /// observation that asks, which is an earlier read's when that found the same tree and
    /// configuration and its rebuild is still owed.
    /// The second result permits an immediate read only when the captured paths
    /// cover all edits under the publication's current rules.
    async fn request_rebuild(
        &self,
        current: &Arc<PublishedWorkspace>,
        (tree, configuration): (&TreeCapture, &ConfigurationFileState),
        phase: wire::ErrorPhase,
        attempts: usize,
    ) -> Result<(u64, bool), ToolFailure> {
        if let Some(asked) = self
            .validation
            .asked_by_a_read(current.epoch, tree, configuration)
        {
            return Ok(asked);
        }
        let names_reach = current.configuration.file_state == *configuration
            && self
                .rebuild_reaches_capture(current, tree.changes(), phase)
                .await?;
        let requested_epoch = self
            .validation
            .ask_for_read(current.epoch, tree, configuration, names_reach)
            .map_err(|error| error.mcp().tool_failure(phase))?;
        rift_tracing::debug!(
            component = "index",
            operation = "index.reconcile",
            attempts,
            requested_epoch,
            "request capture requested a rebuild"
        );
        Ok((requested_epoch, names_reach))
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
    /// attempt has asked for the same no-op rebuild and the read has run out of time.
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
            .filter(|(_, change)| matches!(change, PathChange::Added | PathChange::Removed))
            .map(|(path, _)| path.clone())
            .collect();
        if added_or_removed.is_empty() {
            return Ok(true);
        }
        let published = Arc::clone(current);
        let root = self.root.clone();
        self.lanes
            .read
            .run("observed path read", move || {
                Ok(published.rebuild_moves_every(&root, &added_or_removed))
            })
            .await
            .map_err(|error| error.mcp().tool_failure(phase))
    }

    /// [`Self::compare_tree`], refused while a build path of `current` differs on disk.
    async fn capture_tree(
        &self,
        current: &Arc<PublishedWorkspace>,
    ) -> Result<(TreeCapture, ConfigurationFileState), RiftError> {
        self.compare_tree(current)
            .await?
            .ok_or_else(build_paths_moved)
    }

    /// Compares every selected file with `current` and captures the configuration file's
    /// state, under `current`'s accepted policy, on the worker pool. A file whose proven
    /// stat did not move since `current` read it, or since the last capture compared it,
    /// is not read; [`LastCapture`] names the one rewrite that reuse misses.
    ///
    /// Answers `None` when a path the packages of `current` were resolved by has another
    /// kind on disk, so that `current` does not answer for the tree whatever its files hold.
    async fn compare_tree(
        &self,
        current: &Arc<PublishedWorkspace>,
    ) -> Result<Option<(TreeCapture, ConfigurationFileState)>, RiftError> {
        // The background gives way until this comparison ended.
        let _comparing = self.lanes.gate.comparing();
        #[cfg(test)]
        if let Some((forced, delay)) = self.forced_capture.installed() {
            if !delay.is_zero() {
                let _ = DELAYED_CAPTURE_STARTED.try_with(|started| started());
                tokio::time::sleep(delay).await;
            }
            return forced(current).map(Some);
        }
        if current.preparation.is_some() {
            return self.capture_prepared_tree(current).await.map(Some);
        }
        let root = self.root.clone();
        let reads = Arc::clone(&current.reads);
        let limits = current.configuration.index_limits(self.limits)?;
        let visibility = current.configuration.source_visibility();
        let text_inclusion = current.configuration.text_inclusion();
        let languages = current.configuration.language_file_selections();
        let last_capture = Arc::clone(&self.last_capture);
        let cancellation = self.validation.cancellation.child_token();
        let _ends_with_the_request = cancellation.clone().drop_guard();
        let validation = Arc::clone(&self.validation);
        let configuration = current.configuration.file_state.clone();
        last_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .start(current);
        rift_tracing::debug_span!(
            "index.reconcile",
            component = "index",
            operation = "capture.tree",
            epoch = current.epoch
        )
        .instrument(self.lanes.read.run_with_cancellation(
            "workspace capture",
            cancellation,
            move |cancellation| {
                let observed_epoch = validation.discovery_epoch();
                let recorded = last_capture
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let last = Arc::clone(&recorded.files);
                let epoch = recorded.selection.as_ref().map(|(epoch, _)| *epoch);
                let policy = recorded
                    .selection
                    .as_ref()
                    .is_some_and(|(_, policy)| policy == &configuration);
                let healthy = !validation.watch_failed.load(Ordering::Acquire);
                let selection_current = epoch == Some(observed_epoch) && policy && healthy;
                drop(recorded);
                let cancelled = || cancellation.is_cancelled();
                let published = reads.workspace_index();
                let recaptured = if selection_current {
                    last.recapture_selected_cancellable(&root, limits, published, &cancelled)?
                } else {
                    None
                };
                rift_tracing::info!(
                    component = "index",
                    operation = "capture.selection",
                    prepared = ?epoch,
                    observed_epoch, policy, healthy,
                    reused = recaptured.is_some(),
                    "checked captured selection"
                );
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
                    return Ok(None);
                }
                if cancellation.is_cancelled() {
                    return errors::server::read_cancelled().fail();
                }
                last_capture
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace_if_current(&last, next, observed_epoch, configuration);
                let configuration = rift_tracing::traced!(
                    component = "index",
                    operation = "configuration.capture",
                    { configuration_file_state(&root) }
                );
                Ok(Some((tree, configuration)))
            },
        ))
        .await
    }

    /// Captures the tree beside the publication of a preparation, which holds no file: the
    /// capture names none of the files the preparation still reads.
    async fn capture_prepared_tree(
        &self,
        current: &Arc<PublishedWorkspace>,
    ) -> Result<(TreeCapture, ConfigurationFileState), RiftError> {
        let published = Arc::clone(current);
        let root = self.root.clone();
        let last_capture = Arc::clone(&self.last_capture);
        let cancellation = self.validation.cancellation.child_token();
        let _ends_with_the_request = cancellation.clone().drop_guard();
        self.lanes
            .read
            .run_with_cancellation(
                "prepared workspace capture",
                cancellation,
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
                    Ok((tree, configuration_file_state(&root)))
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
    /// recorded rebuild failure is resolved before the read goes on, so a current-tree read
    /// can report the cause.
    async fn await_current_workspace(
        &self,
        phase: wire::ErrorPhase,
        wait: ReadWait,
    ) -> Result<(Arc<PublishedWorkspace>, Option<Arc<RiftError>>), ToolFailure> {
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
                return Ok((current, Some(error)));
            }
            let capture = match wait {
                ReadWait::Capture => true,
                ReadWait::Rebuild {
                    superseded_seen,
                    requested_epoch,
                } => {
                    current.epoch >= requested_epoch
                        || self
                            .validation
                            .superseded_after(current.epoch.max(superseded_seen))
                            .is_some()
                }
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

/// The map state of a worktree: the recorded build or queue entry stands, so a rebuild
/// keeps its progress, and a served index lifts only a worktree recorded as not indexed.
fn map_worktree_state(
    state: &crate::index_management::WorktreeState,
    served: bool,
) -> rift_protocol::map::MapWorktreeState {
    use crate::index_management::WorktreeState;
    use rift_protocol::map::MapWorktreeState;

    match *state {
        WorktreeState::Indexing { percent } => MapWorktreeState::Indexing { percent },
        WorktreeState::Queued => MapWorktreeState::Queued,
        WorktreeState::Indexed { .. } => MapWorktreeState::Indexed,
        WorktreeState::NotIndexed if served => MapWorktreeState::Indexed,
        WorktreeState::NotIndexed => MapWorktreeState::NotIndexed,
    }
}

/// The map rows of the repository worktrees: the stored records order them (the main
/// worktree, then the newest first); a served index counts as indexed only when no
/// build or queue entry is recorded, so a rebuild keeps its progress.
fn map_worktree_rows(
    worktrees: Vec<rift_history::GitWorktree>,
    stored: Vec<crate::index_management::WorktreeEntry>,
    indexed: &std::collections::BTreeSet<PathBuf>,
    places: Option<&std::collections::BTreeSet<PathBuf>>,
) -> Vec<rift_protocol::map::MapWorktree> {
    let mut worktrees = worktrees
        .into_iter()
        .map(|worktree| (worktree.root().to_path_buf(), worktree))
        .collect::<std::collections::BTreeMap<_, _>>();
    stored
        .into_iter()
        .filter_map(|entry| {
            let worktree = worktrees.remove(&entry.root)?;
            let state = map_worktree_state(&entry.state, indexed.contains(&entry.root));
            let state = if state == rift_protocol::map::MapWorktreeState::Indexed
                && places.is_some_and(|places| !places.contains(&entry.root))
            {
                rift_protocol::map::MapWorktreeState::NotIndexed
            } else {
                state
            };
            Some(rift_protocol::map::MapWorktree {
                context: rift_protocol::context::ReadContext::default()
                    .with_worktree(
                        worktree
                            .name()
                            .map_or(rift_protocol::context::Worktree::Main, |name| {
                                rift_protocol::context::Worktree::Name(name.to_owned())
                            }),
                    )
                    .value(),
                folder: rift_core::without_verbatim_prefix(worktree.root())
                    .display()
                    .to_string(),
                branch: worktree.branch().map(str::to_owned),
                head: worktree
                    .head()
                    .map(rift_history::ResolvedRevision::commit_id),
                state,
            })
        })
        .collect()
}

impl RiftMcp {
    /// Answers with cached counts and settings from one publication, updating any live
    /// language server state from the engine pool serving that configuration.
    ///
    /// The map describes the current tree, so in a Git workspace a recorded rebuild failure
    /// refuses it as it refuses every read of that tree. `output` names the representations
    /// the reader gets.
    async fn read_map_at(
        &self,
        arrived: tokio::time::Instant,
        uri: &str,
        output: OutputPolicy,
    ) -> Result<ReadResourceResult, ErrorData> {
        self.timed_request(arrived, "map", self.map_answer(uri, output))
            .await
            .map_err(ErrorData::from)?
    }

    #[cfg(test)]
    async fn read_map(
        &self,
        uri: &str,
        output: OutputPolicy,
    ) -> Result<ReadResourceResult, ErrorData> {
        self.read_map_at(tokio::time::Instant::now(), uri, output)
            .await
    }

    async fn map_answer(
        &self,
        uri: &str,
        output: OutputPolicy,
    ) -> Result<ReadResourceResult, ErrorData> {
        self.ensure_workspace_root().await?;
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(wire::ErrorPhase::Read, deadline, StoreRead::Unread)
            .await
            .map_err(ErrorData::from)?;
        let current = self
            .with_known_dependency_context(resolved, deadline)
            .await
            .map_err(ErrorData::from)?
            .published;
        let page = resource::map_page(uri)?;
        crate::validation::prepare_workspace_map(
            Arc::clone(&current),
            self.lanes.clone(),
            Arc::clone(&self.validation),
            true,
        )
        .await
        .map_err(|error| error.mcp().tool_error(wire::ErrorPhase::Read))?;
        let published = Arc::clone(&current);
        let cached = self
            .lanes
            .read
            .run_while_awaited("workspace map settings", move |_| {
                Ok(published.cached_map().clone())
            })
            .await
            .map_err(|error| error.mcp().tool_error(wire::ErrorPhase::Read))?;
        if page > 1 {
            return cached.continuation(uri, page, output);
        }
        let mut map = cached.map;
        let roots = match &self.peers {
            Some(peers) => peers.indexed_roots().await,
            None => current
                .preparation
                .is_none()
                .then(|| self.root.clone())
                .into_iter()
                .collect(),
        };
        // Publication and a filesystem check can occupy the entire blocking
        // pool. Resolve all served paths in the worktree read itself.
        let root = self.root.clone();
        let (worktrees, stored, indexed) = self
            .lanes
            .read
            .run("map worktrees", move || {
                let indexed = roots
                    .into_iter()
                    .filter_map(|path| std::fs::canonicalize(path).ok())
                    .collect();
                let worktrees = match rift_history::Repository::discover(&root) {
                    Ok(Some(repository)) => repository.worktrees()?,
                    Ok(None) => return Ok((Vec::new(), Vec::new(), indexed)),
                    Err(error) => {
                        rift_tracing::warn!(
                            component = "mcp",
                            operation = "map worktrees",
                            %error,
                            "the repository worktrees could not be read"
                        );
                        return Ok((Vec::new(), Vec::new(), indexed));
                    }
                };
                let stored = crate::index_management::worktree_states(&root)?;
                Ok((worktrees, stored, indexed))
            })
            .await
            .map_err(|error| error.mcp().tool_error(wire::ErrorPhase::Read))?;
        let places = match &self.peers {
            Some(peers) => peers.indexed_places().await,
            None => None,
        };
        map.worktrees = map_worktree_rows(worktrees, stored, &indexed, places.as_ref());
        if !map.worktrees.is_empty() {
            let server = match self.validation.server_settings() {
                Some(settings) => settings.current(),
                None => self.server_configuration().await,
            };
            map.worktree_limit = u32::try_from(server.workspaces).ok();
        }
        if !map.languages.iter().any(|language| language.lsp.is_some()) {
            return resource::map_answer(uri, &map, output);
        }
        let pool = self.engine_pool_for(&current).await;
        for language in &mut map.languages {
            if let Some(lsp) = &mut language.lsp {
                lsp.state = pool
                    .engine_for(&language.language)
                    .and_then(|engine| pool.state_for_key(engine.process_key()))
                    .unwrap_or(LspState::Stopped);
            }
        }
        resource::map_answer(uri, &map, output)
    }

    /// Refuses cached workspace resources after their root disappears.
    async fn ensure_workspace_root(&self) -> Result<(), ErrorData> {
        let root = self.root.clone();
        let metadata = self
            .lanes
            .read
            .run("map workspace root", move || Ok(std::fs::metadata(root)))
            .await
            .map_err(|error| error.mcp().tool_error(wire::ErrorPhase::Read))?;
        match metadata {
            Ok(metadata) if metadata.is_dir() => Ok(()),
            Ok(_) => errors::server::read_not_found()
                .path(&self.root)
                .mcp()
                .tool_error(wire::ErrorPhase::Read)
                .fail(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                errors::server::read_not_found()
                    .path(&self.root)
                    .mcp()
                    .tool_error(wire::ErrorPhase::Read)
                    .fail()
            }
            Err(error) => errors::server::read_storage()
                .path(&self.root)
                .operation("read workspace root")
                .io(&error)
                .mcp()
                .tool_error(wire::ErrorPhase::Read)
                .fail(),
        }
    }

    /// Resolves the addresses and routes one call under the deadline of its tool.
    async fn answer_tool(
        &self,
        mut request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
        operation: &rift_tracing::Span,
    ) -> Result<CallToolResponse, ErrorData> {
        let _ = context.extensions.insert(operation.clone());
        let parameter_failure = ParameterFailure::default();
        let _ = context.extensions.insert(parameter_failure.clone());
        // The answer writes each typed address of a live file with its worktree before its
        // text is rendered, so the text and the structured content print one address.
        let (worktrees, refused) = self.accepted_worktrees(&mut request).await?;
        crate::output::naming_worktrees(worktrees, async {
            rift_tracing::debug!("tool request started");
            if let Some(error) = refused {
                return refused_call(error, operation);
            }
            if request.name == "symbols" {
                let (published, _) = read_published(&self.published).await.snapshot();
                let examples = match published.reads.canonical_examples(2) {
                    Ok(examples) => examples,
                    Err(error) => {
                        return refused_call(error, operation);
                    }
                };
                let _ = context.extensions.insert(SymbolExamples(examples));
            }
            if request.name == "search_candidates" {
                let answer = one_source_state(self.search_candidates_call(request, operation));
                Box::pin(answer).await
            } else if request.name == "search_retrieval" {
                let answer = one_source_state(self.search_retrieval_call(request));
                Box::pin(answer).await
            } else {
                let routed = ToolCallContext::new(self, request, context);
                let answer = one_source_state(self.tool_router.call(routed));
                match answer.await {
                    Err(error) => {
                        let failure = parameter_failure.take().map_or_else(
                            || ToolFailure::from(error),
                            |failure| ToolFailure::Registered(failure, wire::ErrorPhase::Read),
                        );
                        if let ToolFailure::Registered(failure, _) = &failure {
                            operation.record("error.type", failure.registered().slug().as_str());
                        }
                        failure.into_call_tool_result()
                    }
                    Ok(response) => Ok(response),
                }
            }
        })
        .await
    }
}

impl RiftMcp {
    fn tool_span(
        &self,
        request: &CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> rift_tracing::Span {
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
        span
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for RiftMcp {
    fn accepted_subscription_filter(
        &self,
        _requested: &rmcp::model::SubscriptionFilter,
    ) -> Option<rmcp::model::SubscriptionFilter> {
        Some(crate::checkout_watch::served_subscription())
    }

    async fn listen(
        &self,
        subscription: rmcp::service::SubscriptionContext,
    ) -> Result<(), ErrorData> {
        self.streams.serve(subscription).await
    }

    fn list_skills(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::ListSkillsResult, ErrorData>> {
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("skills/list", {
            answered = reject_cursor(request.as_ref()).map(|()| {
                rmcp::model::ListSkillsResult::with_all_items(vec![crate::skills::entry()])
            });
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(SKILLS_LIST)
            .served(context.protocol_version().as_ref())
            .record(
                &MCP_SERVER_OPERATION_DURATION,
                elapsed,
                Ending::of(&answered),
            );
        std::future::ready(answered)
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
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let arrived = RequestDeadline::from_http(&context.extensions)
            .map_or_else(tokio::time::Instant::now, |index| index.at - index.budget);
        let omitted = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("context"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(rift_protocol::context::ReadContext::search_lacks_worktree);
        let measured =
            McpRequest::tool_call(&request.name).served(context.protocol_version().as_ref());
        // `workspace` routes every record inside the request to this workspace's log store
        // when one process serves several workspaces.
        let span = self.tool_span(&request, &context);
        let operation = span.clone();
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("tools/call", {
            let name = request.name.clone();
            let ended = context.ct.clone();
            let client = comparisons::Client::of(self, &context);
            let answer = request_plan::PACKAGE_CONTEXT_OMITTED
                .scope(omitted, self.answer_tool(request, context, &operation));
            let answer = crate::blocking::answering(
                ended,
                comparisons::CLIENT.scope(client, Box::pin(answer)),
            );
            let timed = self.timed_request(arrived, &name, answer);
            answered = match Box::pin(span.instrument(timed)).await {
                Ok(result) => result,
                Err(failure) => {
                    if let ToolFailure::Registered(error, _) = &failure {
                        operation.record("error.type", error.slug().as_str());
                    }
                    failure.into_call_tool_result()
                }
            };
            operation.in_scope(|| {
                rift_tracing::debug!(
                    is_error = Ending::of_tool_call(&answered) != Ending::Answered,
                    "tool request completed"
                );
            });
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
    /// examples that read a package release in place of the project examples. A repository
    /// with several checkouts lists `context` as required on every tool that reads code.
    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, ErrorData> {
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("tools/list", {
            answered = async {
                reject_cursor(request.as_ref())?;
                let supports_cache_hints = context
                    .protocol_version()
                    .is_some_and(|version| version >= rmcp::model::ProtocolVersion::V_2026_07_28);
                let reads_global = {
                    let (published, _) = read_published(&self.published).await.snapshot();
                    published.configuration.search_configuration().default_scope
                        == SearchScope::Global
                };
                let checkouts = self.streams.checkouts().look().await;
                let mut tools = self.tool_router.list_all();
                if reads_global {
                    crate::schema::serve_global_examples(&mut tools);
                }
                crate::schema::require_context(&mut tools, checkouts);
                let mut result = rmcp::model::ListToolsResult::with_all_items(tools);
                result.ttl_ms = supports_cache_hints.then_some(crate::output::LISTING_TTL_MS);
                result.cache_scope =
                    supports_cache_hints.then_some(rmcp::model::CacheScope::Public);
                Ok(result)
            }
            .await;
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(TOOLS_LIST)
            .served(context.protocol_version().as_ref())
            .record(
                &MCP_SERVER_OPERATION_DURATION,
                elapsed,
                Ending::of(&answered),
            );
        answered
    }

    fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListResourcesResult, ErrorData>> {
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("resources/list", {
            answered = reject_cursor(request.as_ref())
                .map(|()| ListResourcesResult::with_all_items(resource::declared_resources()));
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(RESOURCES_LIST)
            .served(context.protocol_version().as_ref())
            .record(
                &MCP_SERVER_OPERATION_DURATION,
                elapsed,
                Ending::of(&answered),
            );
        std::future::ready(answered)
    }

    fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListResourceTemplatesResult, ErrorData>> {
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("resources/templates/list", {
            answered = reject_cursor(request.as_ref()).map(|()| {
                ListResourceTemplatesResult::with_all_items(vec![
                    rmcp::model::ResourceTemplate::new(
                        "rift://source?namespace={namespace}&path={path}",
                        "source",
                    ),
                ])
            });
        })
        .ok()
        .map(|((), measurement)| measurement.elapsed());
        McpRequest::method(RESOURCE_TEMPLATES_LIST)
            .served(context.protocol_version().as_ref())
            .record(
                &MCP_SERVER_OPERATION_DURATION,
                elapsed,
                Ending::of(&answered),
            );
        std::future::ready(answered)
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let inherited = RequestDeadline::from_http(&context.extensions);
        let arrived =
            inherited.map_or_else(tokio::time::Instant::now, |index| index.at - index.budget);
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
            answered = Box::pin(span.instrument(async {
                if let Some(answer) = crate::skills::read(&request.uri) {
                    let deadline = match inherited {
                        Some(index) => index,
                        None => self.request_deadline().await,
                    };
                    self.published_for_revisions(
                        wire::ErrorPhase::Read,
                        deadline,
                        crate::server::StoreRead::Unread,
                    )
                    .await
                    .map_err(ErrorData::from)?;
                    Ok(answer.into())
                } else if source::is_source(&request.uri) {
                    let source = async {
                        // The answer names the address as the request wrote it.
                        let uri = self.address_folder(&request.uri).await?;
                        self.read_source_resource(&uri).await.map(|mut result| {
                            if uri != request.uri {
                                for content in &mut result.contents {
                                    use rmcp::model::ResourceContents;
                                    if let ResourceContents::TextResourceContents { uri, .. }
                                    | ResourceContents::BlobResourceContents { uri, .. } =
                                        content
                                    {
                                        request.uri.clone_into(uri);
                                    }
                                }
                            }
                            result.into()
                        })
                    };
                    self.timed_request(arrived, "sources", source)
                        .await
                        .map_err(ErrorData::from)?
                } else if resource::is_map_uri(&request.uri) {
                    let output = OutputPolicy::requested(&context.extensions);
                    self.read_map_at(arrived, &request.uri, output)
                        .await
                        .map(Into::into)
                } else {
                    Err(ErrorData::invalid_params(
                        format!(
                            "no resource is published at \"{}\"",
                            rift_core::excerpt(&request.uri)
                        ),
                        None,
                    ))
                }
            }))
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
    /// negotiates the protocol version, with the instructions of the served root; records
    /// the request's duration.
    fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::InitializeResult, ErrorData>> {
        let answered;
        let elapsed = rift_tracing::measure_elapsed!("initialize", {
            context.peer.set_peer_info(request.clone());
            answered = self.negotiate_initialize(&request);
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
        std::future::ready(answered)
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

    /// Answers as rmcp's default does, with the instructions `initialize` answers.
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

    /// Carries the instructions of the served root, which `initialize` and `discover`
    /// answer.
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .enable_resources()
                .enable_skills()
                .build(),
        )
        .with_server_info(Implementation::new("rift", env!("CARGO_PKG_VERSION")))
        .with_instructions(instructions(&self.root));
        info.meta = Some(crate::identity::identity_meta(&self.identity));
        info
    }
}

/// The instructions `initialize` and `server/discover` answer for the project at `root`:
/// they point to `rift://map` first, name each read tool with its use, and say that every
/// call names its worktree when the project has several. `rift mcp` builds the same text
/// from its own root, so a client reads it before the workspace server is up.
pub(crate) fn instructions(root: &Path) -> String {
    let root = rift_core::without_verbatim_prefix(root)
        .display()
        .to_string();
    format!(
        "Rift provides codebase information for {root}. Use it to read the codebase: its index \
         stays in sync with your changes. Read the `rift://map` resource first for the project \
         layout and files; if it recommends extra configuration, apply it with the `rift` CLI. \
         Use `search` to find symbols, `symbols` to read a symbol's outline (useful while \
         planning), and `sources` to read the code of a symbol. Use `change` to compare two \
         worktrees or two branches, and `edges` and `flows` to follow the code paths between \
         symbols. When the repository has more than one checkout, every call that reads code \
         passes `context`, starting with `worktree=` and the worktree name or the folder you \
         work in, for example `worktree=agent-a`. A call without it is refused, and the \
         refusal lists the worktrees. Each answer repeats the context it read.",
        root = rift_core::visible(&root)
    )
}

/// The refusal of `request` when it reads what each worktree has for itself and names no
/// worktree in a repository with several checkouts, listing them; `None` for
/// any other call. A context that names a registered project is left to the tool.
fn context_missing(
    request: &CallToolRequestParams,
    worktrees: &crate::context::AddressWorktrees,
) -> Option<RiftError> {
    let unnamed =
        crate::schema::contexts_without_worktree(&request.name, request.arguments.as_ref());
    unnamed
        .iter()
        .any(|unnamed| unnamed.required && unnamed.context.project().is_none())
        .then(|| worktrees.context_required())
}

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
    pub(crate) async fn shutdown_idle(&self) {
        let pool = Arc::clone(&self.held());
        pool.shutdown_idle().await;
    }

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

    /// A pool that serves no language. The held pool and its sessions stay as they are.
    fn without_engines(&self) -> Arc<EnginePool> {
        Arc::new(EnginePool::new(
            &self.root,
            BTreeMap::new(),
            BTreeMap::new(),
        ))
    }

    /// Hands the held pool the files one publication changed against the one it
    /// replaced, when the pool runs an engine.
    ///
    /// An incremental rebuild's own `change_set` already names those files, so it is
    /// handed on as it stands. A full rebuild names none, so both publications'
    /// file keys are compared, O(files), and only while an engine is running: a pool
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
                &previous.reads.workspace_states(),
                &publishing.reads.workspace_states(),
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

    /// The engine pool serving one captured publication's LSP configuration. An engine reads
    /// the files of the working tree, so a publication of files Git keeps gets a pool
    /// without one.
    async fn engine_pool_for(&self, published: &PublishedWorkspace) -> Arc<EnginePool> {
        let (definitions, bindings) = published.configuration.lsp_runtime_configuration();
        if published.serves_git_files() {
            if !bindings.is_empty() {
                rift_tracing::info!(
                    component = "edges",
                    operation = "read.engine",
                    "a read at a commit or of staged files asks no language engine, so edges \
                     only an engine finds are missing"
                );
            }
            return self.engines.without_engines();
        }
        self.engines.pool_for(definitions, bindings).await
    }

    /// The state of the files the embedded Python engine reads, taken in once for a request,
    /// and `None` when that engine serves no file.
    async fn python_files(
        &self,
        resolved: &ResolvedWorkspace,
    ) -> Result<Option<u64>, rift_error::RiftError> {
        let take_in = || async {
            let engines = self.engine_pool_for(&resolved.published).await;
            let reads = Arc::clone(&resolved.published.reads);
            let revision = move || Ok(reads.python_files_revision(&engines));
            self.lanes.read.run("changed Python files", revision).await
        };
        let revision = resolved.python_files.get_or_try_init(take_in).await?;
        Ok(*revision)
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
    mod source_resources;

    /// A served index keeps the progress of a rebuild and the queue, and lifts only a
    /// worktree recorded as not indexed.
    #[test]
    fn a_served_index_keeps_the_recorded_build_and_queue_states() {
        use crate::index_management::WorktreeState;
        use rift_protocol::map::MapWorktreeState;

        assert_eq!(
            super::map_worktree_state(&WorktreeState::Indexing { percent: 40 }, true),
            MapWorktreeState::Indexing { percent: 40 }
        );
        assert_eq!(
            super::map_worktree_state(&WorktreeState::Queued, true),
            MapWorktreeState::Queued
        );
        assert_eq!(
            super::map_worktree_state(&WorktreeState::NotIndexed, true),
            MapWorktreeState::Indexed
        );
        assert_eq!(
            super::map_worktree_state(&WorktreeState::NotIndexed, false),
            MapWorktreeState::NotIndexed
        );
    }

    /// `initialize` answers the instructions of the served root, whatever the default scope.
    #[tokio::test]
    async fn initialize_answers_the_instructions_of_the_root() -> TestResult {
        Box::pin(assert_instructions_name_the_root(
            rmcp::ClientLifecycleMode::Initialize,
        ))
        .await
    }

    /// `server/discover` answers the instructions `initialize` does.
    #[tokio::test]
    async fn discover_answers_the_instructions_of_the_root() -> TestResult {
        Box::pin(assert_instructions_name_the_root(
            rmcp::ClientLifecycleMode::Discover {
                preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
            },
        ))
        .await
    }

    #[test]
    fn instructions_show_the_hidden_characters_of_the_folder_as_escapes() {
        let text = super::instructions(std::path::Path::new("/work/a\nb\u{202e}c"));
        assert!(
            text.starts_with(
                "Rift provides codebase information for /work/a\\nb\\u{202e}c. Use it"
            ),
            "{text}"
        );
        assert_eq!(text.lines().count(), 1, "{text}");
    }

    /// The instructions name the project folder, point to `rift://map`, and name each read
    /// tool and the `context` argument in backticks.
    #[test]
    fn instructions_name_the_folder_the_map_and_every_read_tool() {
        let text = super::instructions(std::path::Path::new("/work/example-project"));
        assert!(
            text.starts_with("Rift provides codebase information for /work/example-project. "),
            "{text}"
        );
        let tools = RiftMcp::tool_router().list_all();
        for name in ["search", "symbols", "sources", "change", "edges", "flows"] {
            assert!(
                tools.iter().any(|tool| tool.name == name),
                "the served surface must carry {name}"
            );
        }
        for named in [
            "rift://map",
            "search",
            "symbols",
            "sources",
            "change",
            "edges",
            "flows",
            "context",
            "worktree=",
            "worktree=agent-a",
        ] {
            assert!(text.contains(&format!("`{named}`")), "{named}: {text}");
        }
    }

    /// Opens a client with `lifecycle` against a workspace reading its index by default and
    /// one whose `[search] default_scope` is `global`, and asserts the instructions it reads
    /// name the served root and the `search` examples `tools/list` answers follow the scope.
    /// The listing also opens the session a `server/discover` probe leaves unselected.
    async fn assert_instructions_name_the_root(lifecycle: rmcp::ClientLifecycleMode) -> TestResult {
        use rmcp::ClientServiceExt as _;
        for (configuration, reads_global) in [
            ("", false),
            (
                "[global]\nenabled = false\n\n[search]\ndefault_scope = \"global\"\n",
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
                instructions,
                Some(super::instructions(&root)),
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
    /// and a full rebuild's changes come from comparing both publications' file keys.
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
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::owe_publication_hands_on_an_incremental_change_set_and_compares_a_full_one"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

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
            slot.request(
                |session| {
                    let path = asked.clone();
                    Box::pin(async move { session.references(&path, position).await })
                },
                tokio::time::Instant::now() + std::time::Duration::from_secs(30),
            )
        };
        exchange().await?;
        assert!(
            pool.runs_an_engine(),
            "the first exchange started the engine"
        );

        let carried = rift_index::PathChanges::resolve(
            [(
                rift_core::ProjectPath::new("carried.rs")?,
                Some(rift_index::FileRecord::Identity(
                    fixture_file_key_1.clone().file_state(false),
                )),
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
            "the full rebuild compares both publications' file keys: {text}"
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

        let answer = server.read_map("rift://map", OutputPolicy::All).await?;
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
    use std::sync::atomic::Ordering;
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

    use crate::validation::RebuildRequest;

    use super::{OutputPolicy, Parameters, RequestDeadline, RiftMcp};
    use crate::storage::WorkspaceStorage;
    use crate::validation::lexical_double::StoreDouble;
    use crate::validation::{
        LexicalCommitState, LexicalLane, PublishedWorkspace, RebuildOutcome, WorkspaceCandidate,
        build_workspace_candidate, rebuild_workspace, record_rebuild_failure, unwatched,
        workspace_capture,
    };
    use rift_core::ProjectPath as CoreProjectPath;

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    /// A server whose initial preparation has not run, and whose reads wait one second for it.
    pub(super) async fn starting_fixture() -> TestResult<(tempfile::TempDir, super::AssembledServer)>
    {
        starting_fixture_within("1s").await
    }

    /// [`starting_fixture`] whose reads wait `readiness_timeout` for the preparation.
    async fn starting_fixture_within(
        readiness_timeout: &str,
    ) -> TestResult<(tempfile::TempDir, super::AssembledServer)> {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(
            directory.path(),
            &format!("[server]\ntimeouts.index = \"{readiness_timeout}\"\n"),
        )?;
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

    /// Publishes the preparation of `assembled`, then waits until the lexical lane has written
    /// it and indexed its trigrams. The preparation returns when its publication is current and
    /// leaves both to the lane, while a read answers only after them.
    pub(super) async fn finish_preparation(
        assembled: &super::AssembledServer,
        initial: crate::validation::InitialWorkspacePreparation,
    ) -> TestResult {
        crate::validation::prepare_initial_workspace_from(&assembled.context, initial).await?;
        assembled.server.search_index_ready().await?;
        Ok(())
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

    async fn call_syntax(
        client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    ) -> TestResult<CallToolResult> {
        let request = CallToolRequestParams::new("search").with_arguments(arguments(
            &json!({"query": "SELECT ?element { ?element a :SyntaxElement }"}),
        )?);
        Ok(client.call_tool(request).await?)
    }

    /// A read that waited out the readiness timeout while the index was preparing: one
    /// `read_unavailable` failure whose text reports the indexing progress.
    fn assert_indexing_failure(answer: &CallToolResult) {
        assert_eq!(answer.is_error, Some(true), "{answer:?}");
        assert_eq!(
            failure_identity(answer),
            Some("rift.server.read_unavailable"),
            "{answer:?}"
        );
        let text = answer
            .content
            .iter()
            .filter_map(|content| content.as_text())
            .map(|content| content.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("the index is still"), "{text}");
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
        finish_preparation(&assembled, initial).await?;
        assert_eq!(assembled.server.index_status().await.prepared, None);
        assert!(
            assembled
                .server
                .published
                .read()
                .await
                .current
                .map
                .get()
                .is_some(),
            "the map is ready with the first index"
        );
        let map = assembled
            .server
            .read_map("rift://map", OutputPolicy::All)
            .await?;
        assert!(!map.contents.is_empty());
        assert!(!assembled.server.index_status().await.indexing);
        Ok(())
    }

    #[tokio::test]
    async fn resource_reads_wait_until_the_preparation_is_published() -> TestResult {
        // The reads start before the preparation does, so its whole build spends their timeout.
        let (_directory, assembled) = starting_fixture_within("10m").await?;
        let initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let map = assembled.server.read_map("rift://map", OutputPolicy::All);
        let source = assembled
            .server
            .read_source_resource("rift://source?namespace=local&path=src/lib.rs");
        tokio::pin!(map, source);
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(map.as_mut(), context).is_pending());
            assert!(std::future::Future::poll(source.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        crate::validation::prepare_initial_workspace_from(&assembled.context, initial).await?;
        let map = map.await?;
        let value: serde_json::Value =
            serde_json::from_str(&resource_json_text(&map, "rift://map")?)?;
        let rust = value["languages"]
            .as_array()
            .and_then(|languages| {
                languages
                    .iter()
                    .find(|language| language["language"] == "rust")
            })
            .ok_or("published map carries Rust totals")?;
        assert_eq!(rust["files"], 1);
        assert_eq!(rust["symbols"], 1);
        let source = source.await?;
        assert!(matches!(&source.contents[0],
            rmcp::model::ResourceContents::TextResourceContents { text, .. }
                if text == "pub fn beacon() {}\n"));
        Ok(())
    }

    #[tokio::test]
    async fn source_resource_deadline_reports_indexing_progress() -> TestResult {
        let (_directory, assembled) = starting_fixture().await?;
        let _initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let error = assembled
            .server
            .read_source_resource("rift://source?namespace=local&path=src/lib.rs")
            .await
            .expect_err("source waits for publication");
        let text = error.to_string();
        assert!(text.contains("the index is still"), "{text}");
        Ok(())
    }

    /// While the index is prepared, a list answers its local files and names the progress at
    /// each global address. An invalid `rift.toml` fails the whole call, as in every tool.
    #[tokio::test]
    async fn a_list_of_sources_keeps_its_local_files_when_a_global_one_fails() -> TestResult {
        let (directory, assembled) = starting_fixture().await?;
        let package = "namespace=cargo&registry=crates.io&package=demo&revision=1.0.0";
        let request = json!({"source": [
            format!("rift://source?{package}&path=src/lib.rs"),
            "rift://source?namespace=local&path=src/lib.rs",
        ]});
        let request: rift_protocol::mcp_sources::SourcesParams = serde_json::from_value(request)?;
        let answer = assembled
            .server
            .sources(Parameters(request.clone()))
            .await?;
        let answer = serde_json::to_value(answer.0)?;
        let refused = answer["sources"][0]["message"]
            .as_str()
            .ok_or("a refusal")?;
        assert!(refused.contains("the index is still"), "{answer}");
        assert_eq!(
            answer["sources"][1]["text"], "pub fn beacon() {}",
            "{answer}"
        );

        let invalid = "[server]\nlimits.cpu = 0\n";
        fs::write(directory.path().join("rift.toml"), invalid)?;
        let result = assembled.server.sources(Parameters(request)).await;
        let Err(crate::output::ToolFailure::Registered(failure, _)) = result else {
            return Err("an invalid configuration fails the call".into());
        };
        assert_eq!(
            failure.slug(),
            errors::core::configuration_limit_out_of_range::SLUG
        );
        Ok(())
    }

    /// While the initial preparation runs, a read waits the readiness timeout and fails with
    /// the indexing progress; once the preparation is published it answers every fact.
    #[tokio::test]
    async fn reads_fail_with_indexing_progress_until_the_preparation_is_published() -> TestResult {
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
        assert_indexing_failure(&client.call_tool(request.clone()).await?);
        let initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let error = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new("rift://map"))
            .await
            .expect_err("map waits until the preparation is published");
        let text = error.to_string();
        assert!(text.contains("the index is still"), "{text}");

        assert_indexing_failure(&call_syntax(&client).await?);
        assert_indexing_failure(&client.call_tool(request.clone()).await?);

        finish_preparation(&assembled, initial).await?;
        let answer = client.call_tool(request).await?;
        let complete: SearchResult = serde_json::from_value(
            answer
                .structured_content
                .ok_or("structured symbol answer")?,
        )?;
        assert_eq!(complete.results.len(), 1);
        let value = preparation_resource(&client, "rift://map").await?;
        assert!(value.get("warnings").is_none());
        client.cancel().await?;
        serving.await?;
        Ok(())
    }

    /// While the initial preparation runs, a read never captures the tree, so a capture that
    /// would be refused is not its answer: the read fails with the indexing progress.
    #[tokio::test]
    async fn a_read_during_preparation_fails_with_indexing_progress_not_its_capture() -> TestResult
    {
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
        assert_indexing_failure(&client.call_tool(request).await?);
        client.cancel().await?;
        serving.await?;
        Ok(())
    }

    /// A limit refusal fails at once while the initial preparation runs, and a capture
    /// failure is the read's failure once the preparation is published.
    #[tokio::test]
    async fn a_real_failure_around_preparation_still_fails() -> TestResult {
        use rift_protocol::query::{QUERY_MAX_RESULTS, QueryParams};

        let (_directory, assembled) = starting_fixture().await?;
        let initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let limited = assembled
            .server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: "ASK { ?s a :Symbol }".to_owned(),
                max_results: QUERY_MAX_RESULTS + 1,
                ..Default::default()
            })
            .await;
        assert!(limited.is_err(), "a limit refusal must still fail");
        crate::validation::prepare_initial_workspace_from(&assembled.context, initial).await?;
        assembled.server.force_capture(|_| {
            errors::server::read_task()
                .operation("workspace capture")
                .detail("forced internal failure")
                .fail()
        });
        let refused = assembled
            .server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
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

    /// Every read of the index passes the same gate: `symbols`, a syntax query, and `flows` each
    /// fail with the indexing progress while the initial preparation runs.
    #[tokio::test]
    async fn each_read_tool_fails_with_indexing_progress_during_preparation() -> TestResult {
        let (_directory, assembled) = starting_fixture().await?;
        let _initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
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
        let beacon = "rift://symbol/rust/beacon";
        let symbols = client
            .call_tool(
                CallToolRequestParams::new("symbols")
                    .with_arguments(arguments(&symbol_request(beacon)?)?),
            )
            .await?;
        assert_indexing_failure(&symbols);
        let text = &symbols.content[0].as_text().ok_or("error text")?.text;
        assert!(
            text.contains("symbols")
                && text.contains("server.timeouts.index")
                && text.contains("1000ms"),
            "{text}"
        );
        assert_indexing_failure(&call_syntax(&client).await?);
        let address = symbol_request(beacon)?["symbol"].clone();
        let flows = client
            .call_tool(
                CallToolRequestParams::new("flows")
                    .with_arguments(arguments(&json!({"from": address, "to": address}))?),
            )
            .await?;
        assert_indexing_failure(&flows);
        client.cancel().await?;
        serving.await?;
        Ok(())
    }

    /// A capture failure after the preparation is published fails `symbols` and `flows`
    /// with that failure.
    #[tokio::test]
    async fn a_capture_failure_after_preparation_fails_each_read_tool() -> TestResult {
        let (_directory, assembled) = starting_fixture().await?;
        let initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        crate::validation::prepare_initial_workspace_from(&assembled.context, initial).await?;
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
        let beacon = "rift://symbol/rust/beacon";
        let address = symbol_request(beacon)?["symbol"].clone();
        for (tool, parameters) in [
            ("symbols", symbol_request(beacon)?),
            ("flows", json!({"from": address, "to": address})),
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

    #[test]
    fn package_and_runtime_symbols_are_release_symbols_and_project_symbols_are_not() {
        for (id, _released) in [
            ("rift://symbol/rust/demo/beacon", true),
            ("rift://symbol/python/builtins/len", true),
            ("rift://symbol/rust/app/beacon", false),
            ("rift://symbol/rust/app/beacon", false),
        ] {
            let symbol =
                rift_protocol::read::SymbolAddress::parse(id).expect("canonical symbol FQDN");
            assert_eq!(symbol.as_str(), id);
        }
        assert!(rift_protocol::read::SymbolAddress::parse("rift://symbol/").is_err());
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
        assert!(partial.preparation.is_some());
        assert_eq!(
            partial.reads.workspace_index().file_count(),
            0,
            "a build that fails publishes no part of the files"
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
        let map = complete.workspace_map();
        let rust = map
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
            &rift_analysis::analyzer_revision().0,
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
        let publication = current_publication(&restarted).await;
        let derivation = crate::validation::derivation_revision(
            &rift_analysis::analyzer_revision().0,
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
    async fn canonical_fixture() -> TestResult<(
        tempfile::TempDir,
        RiftMcp,
        rift_protocol::read::SymbolAddress,
    )> {
        canonical_fixture_with_configuration("").await
    }

    pub(super) async fn canonical_fixture_with_configuration(
        configuration: &str,
    ) -> TestResult<(
        tempfile::TempDir,
        RiftMcp,
        rift_protocol::read::SymbolAddress,
    )> {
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
        let id = super::declared_fqdn(&published.reads, "beacon")?;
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

    /// Reads the current publication after any pending rebuild.
    async fn fresh_search_symbols(server: &RiftMcp, name: &str) -> TestResult<SearchResult> {
        Ok(search_symbols(server, name).await?)
    }

    impl RiftMcp {
        async fn answered_search(
            &self,
            params: Parameters<SearchParams>,
        ) -> Result<super::Json<SearchResult>, super::ToolFailure> {
            let (answer, _) = self.graph_search(params.0).await?;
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
            WorkspaceCandidate::NeedsWhole { .. }
            | WorkspaceCandidate::ConfigurationChanged
            | WorkspaceCandidate::Superseded => {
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

    /// Even a one-byte part keeps declarations under both text strategies.
    #[tokio::test]
    async fn build_parses_a_file_past_max_file_under_each_strategy() -> TestResult {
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
        assert_eq!(result.results.len(), 1);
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
        assert_eq!(result.results.len(), 1);
        assert!(
            !result.warnings.iter().any(omission),
            "{:?}",
            result.warnings
        );
        let (published, _) = crate::validation::read_published(&server.published)
            .await
            .snapshot();
        let retained = published
            .reads
            .file_warning(&rift_core::ProjectPath::new("wide.rs")?)
            .cloned();
        drop(published);
        assert!(retained.is_none(), "{retained:?}");
        Ok(())
    }

    #[tokio::test]
    async fn build_serves_a_workspace_holding_a_file_that_is_not_utf8() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("invalid.rs"), [0xff])?;
        let valid_declaration = "pub fn valid_declaration() {}\n";
        fs::write(directory.path().join("valid.rs"), valid_declaration)?;
        super::hermetic_workspace(directory.path(), "")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let result = search_symbols(&server, "valid_declaration")
            .await
            .map_err(|error| format!("the valid file must still serve: {error:?}"))?;
        assert_eq!(result.results.len(), 1);
        assert!(
            result.warnings.iter().any(|warning| matches!(
                warning,
                ReadWarning::SourceUnavailable { unit: Some(unit), .. } if unit.as_str().contains("invalid.rs")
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
            server.validation.observe_whole_workspace()?;

            let mut waiting = Box::pin(fresh_search_symbols(server, name));
            assert!(
                tokio::time::timeout(UNWAITED_READ_MAX, waiting.as_mut())
                    .await
                    .is_err(),
                "step {step}: the read must wait for the covering publication"
            );
            record_failure_at(server, server.validation.observed_epoch()).await?;
            server.validation.changed.notify_waiters();
            let refused = tokio::time::timeout(UNWAITED_READ_MAX, waiting)
                .await?
                .expect_err("the failed rebuild ends the wait");
            assert!(
                refused.to_string().contains("injected failure"),
                "{refused}"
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
            let fresh = tokio::time::timeout(UNWAITED_READ_MAX, fresh_search_symbols(server, name))
                .await??;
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
        let limits = WorkspaceIndexLimits::new(100, max_file_bytes, 1 << 20, 32)?;
        let server = RiftMcp::build_settled(directory.path(), limits).await?;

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

        fs::remove_file(directory.path().join(".gitignore"))?;
        let shown = fresh_search_symbols(&server, "policy_hidden").await?;
        assert_eq!(
            shown.results.len(),
            1,
            "a read after the ignore file was removed must answer from policy.rs again: \
             {shown:?}"
        );
        Ok(())
    }

    /// A file turned into a source between the build's read of it and the record of its stat,
    /// and no event follows. The read that finds it asks for a rebuild that reaches it, and
    /// answers from that one; the reads after it ask for nothing.
    #[tokio::test]
    async fn a_read_reaches_a_source_that_opened_under_its_build() -> TestResult {
        use crate::validation::tests::{closed_sources, write_latecomer};

        let path = CoreProjectPath::new("pkg/late.rs")?;
        for source in closed_sources() {
            let case = source.case;
            let directory = tempfile::tempdir()?;
            let file = write_latecomer(directory.path())?;
            super::hermetic_workspace(directory.path(), "")?;
            let assembled = unsupervised_server(directory.path()).await?;
            let server = &assembled.server;
            server.known_dependency_context().await;
            let held = search_symbols(server, "latecomer").await?;
            assert_eq!(held.results.len(), 1, "{case}: {held:?}");

            let (opened, open) = (file.clone(), source.open);
            rift_index::on_catalog_read(
                &file,
                Box::new(move || open(&opened).expect("the source opens under the read")),
            );
            (source.close)(&file)?;
            if !source.leaves_out(&file) {
                (source.open)(&file)?;
                continue;
            }

            let validation = &server.validation;
            let epoch = validation.observe_paths([path.clone()])?;
            let outcome = rebuild_workspace(
                &assembled.context,
                validation.take_pending(),
                workspace_capture(),
            )
            .await?;
            assert_eq!(outcome, RebuildOutcome::Published, "{case}");

            let mut first = Box::pin(search_symbols(server, "latecomer"));
            waits_after(
                first.as_mut(),
                || validation.observed_epoch() > epoch,
                "the first read waits for the rebuild it asked for",
            )
            .await;

            let outcome = rebuild_workspace(
                &assembled.context,
                validation.take_pending(),
                workspace_capture(),
            )
            .await?;
            assert_eq!(outcome, RebuildOutcome::Published, "{case}");
            assert_eq!(first.await?.results.len(), 1, "{case}, first read");
            let asked = validation.observed_epoch();
            assert_eq!(asked, epoch + 1, "{case}, the first read asks once");

            let second = search_symbols(server, "latecomer").await?;
            assert_eq!(second.results.len(), 1, "{case}, second read");
            assert_eq!(
                validation.observed_epoch(),
                asked,
                "{case}, the second read asks for nothing"
            );
        }
        Ok(())
    }

    /// The edit lands after the first publication and before the watcher runs. That watcher
    /// is over another folder, so no event names the edit, and no request asks for it.
    #[tokio::test]
    async fn an_edit_before_the_watcher_runs_is_published_without_a_request() -> TestResult {
        let directory = tempfile::tempdir()?;
        let elsewhere = tempfile::tempdir()?;
        let edited = directory.path().join("lib.rs");
        fs::write(&edited, "pub fn beacon() {}\n")?;
        let configuration = "[server]\nvalidation_interval = \"1h\"\n";
        super::hermetic_workspace(directory.path(), configuration)?;
        let other = elsewhere.path().to_path_buf();
        let assembled = RiftMcp::assemble_settled(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            move |_: &std::path::Path, validation: &Arc<crate::validation::IndexValidation>| {
                fs::write(&edited, "pub fn latecomer() {}\n").expect("the edit is written");
                super::workspace_watcher(&other, validation)
            },
            LexicalLane::spawn,
            None,
        )
        .await?;
        let server = assembled.supervised().await;

        let published = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let changed = server.validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let index = server.published_index().await;
                if index
                    .symbols("latecomer")
                    .is_ok_and(|found| !found.is_empty())
                {
                    return;
                }
                changed.await;
            }
        });
        published
            .await
            .map_err(|_| "the edit made before the watcher ran was not published")?;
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
    async fn server_table_sizes_blocking_pool() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let configured = "[server]\nlimits.cpu = 2\n";
        super::hermetic_workspace(directory.path(), configured)?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        // Work of the new server may hold the permits; how long is not the claim here.
        let held = tokio::time::timeout(
            Duration::from_secs(30),
            server.lanes.read.operations.acquire(),
        )
        .await??;
        assert!(server.lanes.read.operations.available_permits() < 2);
        assert_eq!(server.lanes.read.rayon_pool.current_num_threads(), 2);
        drop(held);
        Ok(())
    }

    #[tokio::test]
    async fn missing_server_table_keeps_default_blocking_policy() -> TestResult {
        let (_directory, server) = fixture().await?;
        let default_table = rift_protocol::configuration::ServerConfiguration::default();
        assert_eq!(
            server.lanes.read.rayon_pool.current_num_threads() as u64,
            default_table.limits.cpu
        );
        Ok(())
    }

    #[tokio::test]
    async fn invalid_configuration_builds_default_blocking_policy() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("rift.toml"),
            "[server]\nlimits.cpu = 0\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let default_table = rift_protocol::configuration::ServerConfiguration::default();
        assert_eq!(
            server.lanes.read.rayon_pool.current_num_threads() as u64,
            default_table.limits.cpu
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
                    .with_arguments(arguments(&symbol_request(&id)?)?),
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
            [
                "change", "edges", "feedback", "flows", "search", "sources", "symbols"
            ]
        );
        assert!(tools.iter().all(|tool| tool.output_schema.is_some()));

        let symbol = client
            .call_tool(
                CallToolRequestParams::new("symbols")
                    .with_arguments(arguments(&symbol_request(&id)?)?),
            )
            .await?;
        let structured = symbol
            .structured_content
            .ok_or("symbols must return structured content")?;
        let structured = &structured["symbols"][0];
        let source_uri = beacon_entry_source(structured, &id)?;

        let search = client
            .call_tool(
                CallToolRequestParams::new("search").with_arguments(arguments(&json!({
                    "query": "SELECT ?symbol { ?symbol a :Symbol ; :name 'beacon' } ORDER BY ?symbol"
                }))?),
            )
            .await?;
        let structured = search
            .structured_content
            .ok_or("search must return structured content")?;
        assert_eq!(structured["answer"]["result"], "bindings");
        assert_eq!(
            structured["answer"]["bindings"],
            json!([
                {"symbol": {"type":"iri", "value":"rift://symbol/rust/beacon"}},
                {"symbol": {"type":"iri", "value":symbol_request(&id)?["symbol"]}}
            ])
        );

        let source_uri = source_uri.to_string();
        let source = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new(
                source_uri.clone(),
            ))
            .await?;
        let [rmcp::model::ResourceContents::TextResourceContents { uri, text, .. }] =
            source.contents.as_slice()
        else {
            return Err("source bytes".into());
        };
        assert_eq!(uri, &source_uri);
        assert_eq!(text, "pub fn beacon() {}");
        let syntax = client.call_tool(CallToolRequestParams::new("search").with_arguments(arguments(&json!({
            "query": format!("SELECT ?index ?kind ?source {{ ?element a :SyntaxElement; :of <{}>; :index ?index; :kind ?kind; :source ?source }} ORDER BY ?index", symbol_request(&id)?["symbol"].as_str().ok_or("public address")?)
        }))?)).await?;
        let structured = syntax
            .structured_content
            .ok_or("syntax query returns structured content")?;
        let rows = structured["answer"]["bindings"]
            .as_array()
            .ok_or("syntax bindings")?;
        assert_eq!(rows[0]["index"]["value"], "0", "{structured}");
        assert_eq!(rows[0]["kind"]["value"], "function_item", "{structured}");
        assert_eq!(rows[0]["source"]["value"], text.as_str(), "{structured}");
        for field in ["path", "position", "scope", "syntax"] {
            let response = client
                .call_tool(
                    CallToolRequestParams::new("symbols")
                        .with_arguments(arguments(&json!({"symbol": id, field: true}))?),
                )
                .await?;
            assert_eq!(response.is_error, Some(true), "{field}: {response:?}");
        }
        client.cancel().await?;
        server_task.await?;
        Ok(())
    }

    fn beacon_entry_source(
        structured: &serde_json::Value,
        id: &rift_protocol::read::SymbolAddress,
    ) -> TestResult<rift_protocol::identity::SourceAddress> {
        assert!(structured.get("outcome").is_none());
        assert_eq!(structured["name"], "beacon");
        assert_eq!(structured["symbol"], symbol_request(id)?["symbol"]);
        let sources = structured["sources"].as_array().ok_or("entry sources")?;
        assert_eq!(sources.len(), 1);
        let source_uri = rift_protocol::identity::SourceAddress::parse(
            sources[0]["source"].as_str().ok_or("source address")?,
        )?;
        assert_eq!(
            source_uri.target(),
            &rift_protocol::identity::SourceTarget::Path("lib.rs".into())
        );
        assert_eq!(
            source_uri.range(),
            Some(&rift_protocol::read::TextRange {
                start: 0,
                end: "pub fn beacon() {}".len() as u64
            })
        );
        assert_eq!(source_uri.selector("project"), None);
        assert_eq!(source_uri.selector("worktree"), None);
        assert!(structured.get("view").is_none());

        Ok(source_uri)
    }

    #[tokio::test]
    async fn initialize_names_its_build_and_serves_the_exported_tool_list() -> TestResult {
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
        let peer_info = client
            .peer_info()
            .ok_or("initialize must advertise server information")?;
        let initialize = serde_json::to_value(peer_info)?;
        let identity: ProductIdentity =
            serde_json::from_value(initialize["_meta"]["sh.volar/rift"].clone())?;
        assert_eq!(identity.version, env!("CARGO_PKG_VERSION"));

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

    /// A folder at the metrics path refuses startup and stays in place.
    #[tokio::test]
    async fn build_refuses_and_preserves_a_folder_at_the_metrics_database() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let state_directory = directory.path().join(".rift");
        fs::create_dir_all(&state_directory)?;
        let metrics_path = state_directory.join("metrics");
        fs::create_dir(&metrics_path)?;
        super::hermetic_workspace(directory.path(), "")?;

        let error = RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default())
            .await
            .expect_err("a folder at the metrics path refuses startup");
        assert_eq!(error.slug(), errors::index::database_failed::SLUG);
        assert!(fs::metadata(metrics_path)?.is_dir());
        Ok(())
    }

    /// Building the server starts lexical publication; the first search waits for the
    /// committed rows before answering a prose query.
    #[tokio::test]
    async fn the_first_search_waits_for_the_store_started_by_build() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("guide.txt"),
            "the earlier guide covers every legacy sensor ".repeat(24_000),
        )?;
        super::hermetic_workspace(directory.path(), "[search.text]\nmax_chunk = \"1kb\"\n")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;

        let first = run_search(&server, "legacy sensor").await?;
        assert!(first.warnings.is_empty());
        assert!(hit_paths(&serde_json::to_value(&first)?).contains(&"guide.txt"));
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
                CallToolRequestParams::new("symbols").with_arguments(arguments(&{
                    let mut request = symbol_request(&id)?;
                    request["max_results"] = json!(0);
                    request
                })?),
            )
            .await?;
        client.cancel().await?;
        server_task.await?.map_err(std::io::Error::other)?;
        let text = assert_error_result(&result, "invalid_request")?;
        assert!(text.contains("field max_results"), "{text}");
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
            text.contains("accepted context, include, max_results, page, query"),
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
        let result = failing_call(
            &json!({"symbol": "rift://symbol/typescript/example#parse", "direction": "sideways"}),
            "edges",
        )
        .await?;
        let text = assert_error_result(&result, "invalid_request")?;
        assert!(text.contains("accepted in, out"), "{text}");
        assert!(text.contains("field direction"), "{text}");
        assert!(text.contains("tool edges"), "{text}");
        assert!(!text.contains("unknown variant"), "{text}");
        Ok(())
    }

    #[tokio::test]
    async fn symbols_and_edges_refuse_unknown_registry_as_invalid_params() -> TestResult {
        for tool in ["symbols", "edges"] {
            let result = failing_call(
                &json!({
                    "fqdn": "rift://symbol/typescript/example#parse",
                    "context": {"kind":"package", "manager":"npm", "name":"example", "registry":"registry.example/team"}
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
            assert!(text.contains("context"), "{text}");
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
        let identity = super::declared_fqdn(reads, name)?;
        let parsed = rift_protocol::identity::SymbolAddress::parse(identity.as_str())?;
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
            history_fill,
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
        // This fixture has already published and runs without a supervisor.
        if let Some(fill) = history_fill {
            fill.start();
        }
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
        rift_history::fixture::init(directory.path());
        rift_history::fixture::commit_all(directory.path(), "track engine source");
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let published = Arc::clone(&server.published.read().await.current);
        assert!(
            server
                .engine_tree_matches(&resolved_tree(&published))
                .await?
        );
        fs::write(directory.path().join("lib.rs"), "pub fn later() {}\n")?;
        assert!(
            !server
                .engine_tree_matches(&resolved_tree(&published))
                .await?
        );
        let resolved = super::ResolvedWorkspace::current(Arc::clone(&published), Duration::ZERO);
        let seed = captured_traversal_seed(&published.reads, "beacon")?;
        for contributions in [json!(["calls"]), json!(["implements"])] {
            let mut request = json!({"traversal": {
                "seed": seed,
                "direction": "in", "depth": 1
            }});
            request["traversal"]["kinds"] = contributions;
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
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let published = Arc::clone(&server.published.read().await.current);
        assert!(
            server
                .engine_tree_matches(&resolved_tree(&published))
                .await?
        );
        super::hermetic_workspace(directory.path(), "[languages.rust]\nenabled = false\n")?;
        assert!(
            !server
                .engine_tree_matches(&resolved_tree(&published))
                .await?
        );
        server
            .validation
            .observe_paths([CoreProjectPath::new("lib.rs")?])?;
        let pending = server.validation.take_pending();
        assert_eq!(
            rebuild_workspace(&assembled.context, pending, workspace_capture()).await?,
            RebuildOutcome::Published
        );
        let restored = Arc::clone(&server.published.read().await.current);
        assert!(
            server
                .engine_tree_matches(&resolved_tree(&restored))
                .await?
        );
        super::hermetic_workspace(directory.path(), "[languages.rust]\nenabled = false\n")?;
        assert!(
            !server
                .engine_tree_matches(&resolved_tree(&restored))
                .await?
        );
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
        assert_eq!(deadline.graph_check_end(), revalidation);
        assert_eq!(deadline.at() - revalidation, Duration::from_millis(100));
        assert_eq!(deadline.at() - started, budget);
        assert_eq!(deadline.graph_walk_end(budget), started);
    }

    #[tokio::test]
    async fn a_tool_gets_its_whole_time_after_the_index_is_ready() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(
            &root,
            "[server.timeouts]\nindex = '1s'\nsymbols = '200ms'\n",
        )?;
        let assembled = unsupervised_server(&root).await?;
        let server = &assembled.server;
        server.force_capture_after(Duration::from_millis(950), move |current| {
            captured_tree(&root, current)
        });
        tokio::time::pause();
        let arrived = tokio::time::Instant::now();
        let answer = async {
            let deadline = server.request_deadline().await;
            let resolved = server
                .published_for_revisions(
                    super::wire::ErrorPhase::Read,
                    deadline,
                    super::StoreRead::Unread,
                )
                .await?;
            assert_eq!(deadline.remaining(), Duration::from_millis(200));
            tokio::time::sleep(Duration::from_millis(100)).await;
            let later = server.request_deadline().await;
            assert_eq!(later.at(), deadline.at());
            assert!(later.remaining() <= Duration::from_millis(100));
            drop(resolved);
            Ok::<_, super::ToolFailure>(())
        };
        server.timed_request(arrived, "symbols", answer).await??;
        assert!(arrived.elapsed() > Duration::from_secs(1));
        Ok(())
    }

    /// Work that runs past the deadline of its request is refused then, and told to end.
    #[tokio::test]
    async fn work_ends_with_the_time_of_its_request() -> TestResult {
        const STEP_MAX: Duration = Duration::from_secs(2);
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(directory.path(), "[server.timeouts]\nchange = '20ms'\n")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let (told, was_told) = std::sync::mpsc::channel();
        let work = async {
            server
                .published_for_revisions(
                    super::wire::ErrorPhase::Read,
                    server.request_deadline().await,
                    super::StoreRead::Unread,
                )
                .await?;
            let selection = serde_json::from_value(json!({"from": {"revision":"HEAD"}}))
                .expect("a comparison with live files");
            server
                .run_comparison("long comparison", selection, move |_, awaited| {
                    let begun = std::time::Instant::now();
                    while !awaited.is_cancelled() && begun.elapsed() < STEP_MAX {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    told.send(awaited.is_cancelled()).map_err(|error| {
                        errors::server::read_task()
                            .operation("long comparison")
                            .detail(error.to_string())
                            .error()
                    })
                })
                .await
                .map_err(super::candidates::read_failure)
        };
        let refusal = server
            .timed_request(tokio::time::Instant::now(), "change", work)
            .await
            .expect_err("the work outlasts its time");
        let super::ToolFailure::Registered(error, _) = &refusal else {
            return Err("a registered failure".into());
        };
        assert_eq!(
            error.registered().slug(),
            errors::server::read_unavailable::SLUG
        );
        let detail = refusal.to_string();
        assert!(
            detail.contains("server.timeouts.change") && detail.contains("20ms"),
            "{refusal}"
        );
        assert!(was_told.recv_timeout(STEP_MAX)?, "the worker is free again");
        Ok(())
    }

    #[tokio::test]
    async fn stored_answers_shutdown_joins_two_workers_and_drops_the_queued_request() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let (entered, mut events) = tokio::sync::mpsc::unbounded_channel();
        let launch = |id: u8| {
            let entered = entered.clone();
            Box::pin(server.comparison(Arc::from([id]), move |token| async move {
                entered.send(id).expect("waiting");
                token.cancelled().await;
                tokio::task::yield_now().await;
                entered.send(id + 10).expect("waiting");
                errors::server::read_cancelled().fail()
            }))
        };
        for id in 1..=2 {
            let mut worker = launch(id);
            tokio::select! { _ = &mut worker => panic!("worker ended early"), event=events.recv()=>assert_eq!(event,Some(id)) }
        }
        let mut third = launch(3);
        tokio::select! { biased; _ = &mut third => panic!("worker ended early"), ()=tokio::task::yield_now()=>{} }
        drop(third);
        server
            .index_supervisor()
            .shutdown(tokio::time::Instant::now() + Duration::from_secs(30))
            .await?;
        let mut ended = [events.try_recv()?, events.try_recv()?];
        ended.sort_unstable();
        assert_eq!(ended, [11, 12]);
        Ok(())
    }

    #[tokio::test]
    async fn stored_answers_waiters_cancel_independently() -> TestResult {
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let key = Arc::<[u8]>::from(&b"pair"[..]);
        let ended = tokio_util::sync::CancellationToken::new();
        let (start, mut running) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        let first = server.comparison(Arc::clone(&key), move |token| async move {
            start.send(token).expect("waiting");
            wait.await.expect("release");
            Ok(crate::stored_answers::Comparison::default())
        });
        let mut first = Box::pin(crate::blocking::answering(ended.clone(), first));
        let token = tokio::select! { _ = &mut first => panic!("worker ended early"), worker=&mut running=>worker? };
        let mut other = Box::pin(server.comparison(key, |_| async { panic!("one job per key") }));
        tokio::select! { biased; _ = &mut other => panic!("worker ended early"), ()=tokio::task::yield_now()=>{} }
        ended.cancel();
        assert!(first.await.is_err());
        assert!(!token.is_cancelled());
        release.send(()).expect("worker alive");
        other.await?;
        Ok(())
    }

    #[tokio::test]
    async fn stored_answers_stop_when_the_last_waiter_cancels() -> TestResult {
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let ended = tokio_util::sync::CancellationToken::new();
        let (start, mut running) = tokio::sync::oneshot::channel();
        let work = server.comparison(Arc::from([1]), move |token| async move {
            start.send(token.clone()).expect("waiting");
            token.cancelled().await;
            errors::server::read_cancelled().fail()
        });
        let mut answer = Box::pin(crate::blocking::answering(ended.clone(), work));
        let token = tokio::select! {
            worker = &mut running => worker?,
            _ = &mut answer => panic!("worker ended early"),
        };
        ended.cancel();
        assert!(answer.await.is_err());
        assert!(token.is_cancelled());
        server.validation.comparisons.close();
        server.validation.comparisons.wait().await;
        Ok(())
    }

    #[tokio::test]
    async fn stored_answers_retry_starts_fresh_while_a_cancelled_job_exits() -> TestResult {
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let key = Arc::<[u8]>::from(&b"pair"[..]);
        let ended = tokio_util::sync::CancellationToken::new();
        let (start, mut running) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        let first = server.comparison(Arc::clone(&key), move |token| async move {
            start.send(token).expect("waiting");
            wait.await.expect("release");
            errors::server::read_cancelled().fail()
        });
        let mut first = Box::pin(crate::blocking::answering(ended.clone(), first));
        let token = tokio::select! {
            worker = &mut running => worker?,
            _ = &mut first => panic!("worker ended early"),
        };
        ended.cancel();
        assert!(first.await.is_err());
        assert!(token.is_cancelled());

        let mut retry = Box::pin(server.comparison(key, |token| async move {
            assert!(!token.is_cancelled());
            Ok(crate::stored_answers::Comparison::default())
        }));
        // Register the retry while the cancelled worker still holds its place.
        assert!(futures_util::poll!(retry.as_mut()).is_pending());
        release.send(()).expect("worker alive");
        retry.await?;
        Ok(())
    }

    #[tokio::test]
    async fn stored_answers_expire_five_minutes_after_the_last_waiter() -> TestResult {
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let key = Arc::<[u8]>::from(&b"pair"[..]);
        let (started, mut running) = tokio::sync::oneshot::channel();
        tokio::time::pause();
        let mut answer = Box::pin(
            server.comparison(Arc::clone(&key), move |token| async move {
                started.send(token.clone()).expect("waiting for worker");
                token.cancelled().await;
                errors::server::read_cancelled().fail()
            }),
        );
        let token = tokio::select! {
            worker = &mut running => worker?,
            _ = &mut answer => panic!("worker ended early"),
        };
        drop(answer);
        tokio::time::advance(Duration::from_secs(240)).await;
        let mut retry = Box::pin(server.comparison(key, |_| async { panic!("already running") }));
        tokio::select! {
            biased;
            _ = &mut retry => panic!("worker ended early"),
            () = tokio::task::yield_now() => {}
        }
        drop(retry);
        tokio::time::advance(Duration::from_secs(299)).await;
        tokio::task::yield_now().await;
        assert!(!token.is_cancelled());
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::time::timeout(Duration::from_secs(1), token.cancelled()).await?;
        Ok(())
    }

    #[tokio::test]
    async fn stored_answers_retry_recomputes_an_unclaimed_result() -> TestResult {
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(directory.path(), "")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let key = Arc::<[u8]>::from(&b"pair"[..]);
        let (release, wait) = tokio::sync::oneshot::channel();
        let mut first = Box::pin(server.comparison(Arc::clone(&key), |_| async move {
            wait.await.expect("release");
            Ok(crate::stored_answers::Comparison {
                change: rift_server::CommitComparison {
                    complete: true,
                    ..Default::default()
                },
                ..Default::default()
            })
        }));
        tokio::select! {
            biased;
            _ = &mut first => panic!("worker ended early"),
            () = tokio::task::yield_now() => {}
        }
        drop(first);
        release.send(()).expect("worker alive");
        while !server.validation.comparisons.is_empty() {
            tokio::task::yield_now().await;
        }
        let retry = server
            .comparison(key, |_| async { errors::server::read_cancelled().fail() })
            .await;
        assert!(
            retry.is_err(),
            "a retry must run its own comparison after a miss"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_unshared_comparison_of_two_commits_stops_at_the_reply_timeout() -> TestResult {
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(directory.path(), "[server.timeouts]\nchange = '100ms'\n")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let selection = serde_json::from_value(json!({
            "from": {"revision":"HEAD~1"}, "to": {"revision":"HEAD"}
        }))?;
        let (release, wait) = std::sync::mpsc::channel();
        let (report, finished) = tokio::sync::oneshot::channel();
        let client = tokio_util::sync::CancellationToken::new();
        let answer = async {
            server
                .published_for_revisions(
                    super::wire::ErrorPhase::Read,
                    server.request_deadline().await,
                    super::StoreRead::Unread,
                )
                .await?;
            server
                .run_comparison("comparison of commits", selection, move |_, token| {
                    let released = wait.recv_timeout(Duration::from_secs(2)).is_ok();
                    let _ = report.send(released && token.is_cancelled());
                    Ok(())
                })
                .await
                .map_err(super::candidates::read_failure)
        };
        let request = server.timed_request(tokio::time::Instant::now(), "change", answer);
        let refusal = Box::pin(crate::blocking::answering(client.clone(), request))
            .await
            .expect_err("the answer is late");
        assert!(
            refusal.to_string().contains("server.timeouts.change"),
            "{refusal}"
        );
        assert!(!client.is_cancelled());
        release.send(())?;
        assert!(tokio::time::timeout(Duration::from_secs(1), finished).await??);
        Ok(())
    }

    #[tokio::test]
    async fn the_search_timeout_stops_a_running_graph_worker() -> TestResult {
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(directory.path(), "[server.timeouts]\nsearch = '200ms'\n")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let (stopped, cancelled) = tokio::sync::oneshot::channel();
        let answer = async {
            server
                .published_for_revisions(
                    super::wire::ErrorPhase::Read,
                    server.request_deadline().await,
                    super::StoreRead::Unread,
                )
                .await?;
            server
                .lanes
                .run_graph_query("graph query", move |token| {
                    let started = std::time::Instant::now();
                    while !token.is_cancelled() && started.elapsed() < Duration::from_secs(2) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    let _ = stopped.send(token.is_cancelled());
                    Ok(())
                })
                .await
                .map_err(super::candidates::read_failure)
        };
        let refusal = server
            .timed_request(tokio::time::Instant::now(), "search", answer)
            .await
            .expect_err("the query outlasts the search");
        assert!(
            refusal.to_string().contains("server.timeouts.search"),
            "{refusal}"
        );
        assert!(tokio::time::timeout(Duration::from_secs(1), cancelled).await??);
        Ok(())
    }

    #[tokio::test]
    async fn admission_before_readiness_spends_only_index_time() -> TestResult {
        let directory = tempfile::tempdir()?;
        super::hermetic_workspace(
            directory.path(),
            "[server]\nlimits.cpu=1\n[server.timeouts]\nindex='1s'\nsearch='100ms'\n",
        )?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        server.delay_capture(Duration::from_millis(10));
        tokio::time::pause();
        for wait in [50, 150] {
            let permit = Arc::clone(&server.lanes.read.operations)
                .acquire_owned()
                .await?;
            let release = async move {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                drop(permit);
            };
            let answer = async {
                let deadline = server.request_deadline().await;
                let token = tokio_util::sync::CancellationToken::new();
                let parser = server.lanes.read.admit("graph query parse", &token).await?;
                drop(parser);
                server
                    .published_for_revisions(
                        super::wire::ErrorPhase::Read,
                        deadline,
                        super::StoreRead::Unread,
                    )
                    .await?;
                assert_eq!(deadline.remaining(), Duration::from_millis(100));
                Ok::<_, Box<dyn std::error::Error>>(())
            };
            let timed = server.timed_request(tokio::time::Instant::now(), "search", answer);
            let (result, ()) = tokio::join!(timed, release);
            result??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_source_timeout_releases_a_worker_already_reading_bytes() -> TestResult {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("file"), vec![b'x'; 256 * 1024])?;
        super::hermetic_workspace(
            directory.path(),
            "[server]\nlimits.cpu=1\n[server.timeouts]\nsources='100ms'\n",
        )?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        let checks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&checks);
        let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
        let hold = move |ended: &tokio_util::sync::CancellationToken| {
            // The first chunk has been read and the worker still owns its permit.
            if observed.fetch_add(1, Ordering::Relaxed) == 1 {
                let began = std::time::Instant::now();
                while !ended.is_cancelled() && began.elapsed() < Duration::from_secs(2) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let _ = send.send(ended.is_cancelled());
            }
        };
        let answer = server.read_source_resource("rift://source?namespace=local&path=file");
        let read = super::source::BYTE_READ.scope(Arc::new(hold), answer);
        let failure = server
            .timed_request(tokio::time::Instant::now(), "sources", read)
            .await
            .expect_err("the byte read is held");
        assert!(
            failure.to_string().contains("server.timeouts.sources"),
            "{failure}"
        );
        assert!(checks.load(Ordering::Relaxed) >= 2);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), received.recv()).await?,
            Some(true)
        );
        let _permit = tokio::time::timeout(
            Duration::from_secs(1),
            server.lanes.read.operations.acquire(),
        )
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn each_tool_timeout_includes_the_wait_for_a_worker() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(
            directory.path(),
            r#"
[server]
limits.cpu = 1
[server.timeouts]
index = "1s"
symbols = "41ms"
sources = "42ms"
change = "43ms"
edges = "44ms"
flows = "45ms"
search = "46ms"
map = "47ms"
"#,
        )?;
        let assembled = unsupervised_server(directory.path()).await?;
        let mut server = assembled.server.clone();
        // Let parsing, capture and store validation use the read worker.
        // Hold both the read and graph workers once the index is ready.
        server.hold_tool_workers = true;
        let (transport, connection) = tokio::io::duplex(64 * 1024);
        let (serving, client) = tokio::join!(server.serve(transport), ().serve(connection));
        let (serving, client) = (serving?, client?);
        let symbol = symbol_request("rift://symbol/rust/beacon")?;
        let address = &symbol["symbol"];
        let source = "rift://source?namespace=local&path=lib.rs";
        for (tool, time, params) in [
            ("symbols", "41ms", symbol.clone()),
            ("sources", "42ms", json!({"source": source})),
            ("change", "43ms", json!({})),
            ("edges", "44ms", symbol.clone()),
            ("flows", "45ms", json!({"from": address, "to": address})),
            ("search", "46ms", json!({"query": "ASK {}"})),
        ] {
            let request = CallToolRequestParams::new(tool).with_arguments(arguments(&params)?);
            let answer = client.call_tool(request).await?;
            assert_eq!(answer.is_error, Some(true), "{answer:?}");
            let text = &answer.content[0].as_text().ok_or("error text")?.text;
            assert!(
                text.contains(&format!("server.timeouts.{tool}")) && text.contains(time),
                "{text}"
            );
        }
        for (uri, key, time) in [("rift://map", "map", "47ms"), (source, "sources", "42ms")] {
            let error = client
                .read_resource(rmcp::model::ReadResourceRequestParams::new(uri))
                .await
                .expect_err("the worker is busy")
                .to_string();
            assert!(
                error.contains(&format!("server.timeouts.{key}")) && error.contains(time),
                "{error}"
            );
        }
        client.cancel().await?;
        serving.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_graph_query_no_worker_was_free_for_says_so() -> TestResult {
        use rift_protocol::query::{QueryLanguage, QueryParams};

        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "[server]\ntimeouts.index = '1s'\n")?;
        let mut assembled = unsupervised_server(directory.path()).await?;
        assembled.server.lanes = super::WorkerLanes::isolated(1);
        let permit = Arc::clone(&assembled.server.lanes.read.operations)
            .acquire_owned()
            .await?;
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let result = assembled
            .server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                language: QueryLanguage::Sparql,
                query: "ASK {}".to_owned(),
                ..Default::default()
            })
            .await;
        let Err(failure) = result else {
            return Err("an unavailable graph worker must exhaust the request deadline".into());
        };
        assert!(
            format!("{failure:?}").contains("rift.server.read_unavailable"),
            "{failure:?}"
        );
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
    pub(super) const ANALYZING_ENGINE: &str = r#"frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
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
    async fn graph_engine_wait_cut_returns_a_typed_readiness_failure() -> TestResult {
        use rift_protocol::query::{QueryLanguage, QueryParams};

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
                "[server]\ntimeouts.index = '1s'\n[languages.rust.lsp]\ncommand = ['sh', {}]\n",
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
        for query in [
            "SELECT ?s ?t { ?s :calls ?t }".to_owned(),
            format!(
                "SELECT ?usage {{ <{}> :usages ?usage }}",
                symbol_request(&worker)?["symbol"]
                    .as_str()
                    .ok_or("public address")?
            ),
        ] {
            let result = server
                .graph_query(QueryParams {
                    context: rift_protocol::identity::SymbolNamespace::Local,
                    language: QueryLanguage::Sparql,
                    query,
                    ..Default::default()
                })
                .await;
            assert_readiness_failure(result)?;
        }
        server.engine_pool().await.shutdown().await;
        Ok(())
    }

    #[cfg(unix)]
    fn assert_readiness_failure<T>(result: Result<T, crate::output::ToolFailure>) -> TestResult {
        let Err(crate::output::ToolFailure::Registered(failure, _)) = result else {
            return Err("a registered readiness failure".into());
        };
        let error = failure.registered();
        assert!(
            error.slug() == errors::lsp::engine_analyzing::SLUG
                || error.slug() == errors::server::read_unavailable::SLUG,
            "{error}"
        );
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
    async fn inventory_readiness_refusal_rejects_each_query_shape() -> TestResult {
        use rift_protocol::query::QueryParams;

        let calls = "SELECT ?s ?t { ?s :calls ?t }";
        for (explicit, query) in [
            (false, calls),
            (true, calls),
            (false, "ASK { ?s :calls ?t . FILTER(?s = ?t) }"),
            (false, "SELECT (COUNT(?s) AS ?n) { ?s :calls ?t }"),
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
                        "[server]\ntimeouts.index = '1s'\n",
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
            delay_inventory_revalidation(server, directory.path().canonicalize()?);
            let result = server
                .graph_query(QueryParams {
                    context: rift_protocol::identity::SymbolNamespace::Local,
                    query: query.to_owned(),
                    revision: explicit.then(|| revision.clone()),
                    ..Default::default()
                })
                .await;
            assert_readiness_failure(result)?;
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

    #[cfg(unix)]
    fn ready_inventory_workspace(
        directory: &std::path::Path,
        engine: &std::path::Path,
    ) -> TestResult {
        let script = engine.join("engine.sh");
        fs::write(&script, READY_CALLS_ENGINE)?;
        fs::write(
            directory.join("lib.rs"),
            "pub fn beacon() {}\npub fn caller() { beacon(); }\n",
        )?;
        captured_rust_traversal_metadata(directory)?;
        super::hermetic_workspace(
            directory,
            &format!(
                concat!(
                    "[server]\ntimeouts.index = '3s'\n",
                    "[languages.rust.lsp]\nsettle_delay = '10ms'\ncommand = ['sh', {}]\n",
                ),
                serde_json::to_string(&script)?,
            ),
        )?;
        Ok(())
    }

    #[cfg(unix)]
    fn inventory_calls() -> rift_protocol::query::QueryParams {
        use rift_protocol::query::QueryParams;

        QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: "SELECT ?s ?t { ?s :calls ?t }".to_owned(),
            ..Default::default()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abandoned_inventory_check_cannot_keep_a_query_waiting_for_every_worker() -> TestResult
    {
        Box::pin(assert_captured_edges_worker_cutoff(inventory_calls())).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abandoned_inventory_check_bounds_the_worker_wait_inside_local_search() -> TestResult {
        let params = rift_protocol::query::QueryParams {
            query: "SELECT ?t { ?s :calls ?t . SERVICE :search { \
                    ?h :query 'beacon' . ?h :scope 'local' . ?h :symbol ?t } }"
                .to_owned(),
            ..inventory_calls()
        };
        Box::pin(assert_captured_edges_worker_cutoff(params)).await
    }

    #[cfg(unix)]
    async fn assert_captured_edges_worker_cutoff(
        params: rift_protocol::query::QueryParams,
    ) -> TestResult {
        use tokio::time::Instant;

        let engine = tempfile::tempdir()?;
        let directory = tempfile::tempdir()?;
        ready_inventory_workspace(directory.path(), engine.path())?;
        let mut assembled = unsupervised_server(directory.path()).await?;
        let server = &mut assembled.server;
        server.lanes = super::WorkerLanes::isolated(1);
        let _warm = server
            .graph_query(inventory_calls())
            .await
            .map_err(|error| format!("warm inventory: {error:?}"))?;
        let current = Arc::clone(&server.published.read().await.current);
        current.engine_inventory.clear().await;
        delay_inventory_revalidation(server, directory.path().canonicalize()?);
        let held = Arc::new(std::sync::OnceLock::new());
        let keep = Arc::clone(&held);
        let lanes = server.lanes.clone();
        let occupy = move || {
            keep.get_or_init(|| {
                tokio::time::pause();
                lanes.hold_tool_workers()
            });
        };
        let (_recorder, mut logs) = rift_tracing::ScopedRecorder::builder().install()?;
        let deadline = super::RequestDeadline::starting(Duration::from_secs(3));
        let query = super::LIST_DEADLINE.scope(deadline, server.graph_query(params));
        let result = super::DELAYED_CAPTURE_STARTED
            .scope(Box::new(occupy), query)
            .await;
        let returned = Instant::now();
        assert!(
            held.get().is_some(),
            "the engine answered before its check stalled"
        );
        tokio::time::resume();
        drop(held);
        server.engine_pool().await.shutdown().await;
        let Err(crate::output::ToolFailure::Registered(failure, _)) = result else {
            return Err("no worker could evaluate the captured calls".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        assert!(
            returned < deadline.at(),
            "the worker wait spent the request deadline"
        );
        assert!(
            failure.registered().detail().contains("captured edges"),
            "{failure}"
        );
        assert!(logs.queued_records().iter().any(|record| {
            record.level() == "warn" && record.message().contains("captured edges")
        }));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn late_inventory_revalidation_keeps_captured_calls_with_an_engine_warning() -> TestResult
    {
        use rift_protocol::query::QueryReadResult;

        let engine = tempfile::tempdir()?;
        let directory = tempfile::tempdir()?;
        ready_inventory_workspace(directory.path(), engine.path())?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        // The engine starts and settles outside the timed request, whose budget then holds
        // the warm engine's few exchanges and the check that never ends.
        let QueryReadResult::Results(warm) = server
            .graph_query(inventory_calls())
            .await
            .map_err(|failure| format!("the warming query must answer: {failure:?}"))?
            .0
            .result
        else {
            return Err("the warming query must answer rows".into());
        };
        assert!(
            matches!(&warm.answer, rift_protocol::query::QueryAnswer::Bindings { bindings, .. } if bindings.len() == 1)
        );
        // The dependency context may have been published since: clear the cache it serves.
        let current = Arc::clone(&server.published.read().await.current);
        current.engine_inventory.clear().await;
        delay_inventory_revalidation(server, directory.path().canonicalize()?);
        let QueryReadResult::Results(captured) = server
            .graph_query(inventory_calls())
            .await
            .map_err(|failure| format!("captured calls must answer: {failure:?}"))?
            .0
            .result
        else {
            return Err("expected captured calls".into());
        };
        assert_eq!(captured.answer, warm.answer);
        assert!(
            captured.warnings.iter().any(|warning| matches!(
                warning,
                rift_protocol::read::ReadWarning::EngineAnalysisUnavailable { .. }
            )),
            "{:?}",
            captured.warnings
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
            .published_workspace(
                rift_protocol::error::ErrorPhase::Read,
                deadline,
                crate::server::StoreRead::Rows,
            )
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
            .published_workspace(
                rift_protocol::error::ErrorPhase::Read,
                deadline,
                crate::server::StoreRead::Rows,
            )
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

    /// `main.py` after `edit` edits: `caller` calls `serve` after an odd one, and names the
    /// edit either way.
    fn main_module(edit: usize) -> String {
        if edit % 2 == 1 {
            format!("from service import serve\n\ndef caller() -> int:\n    return serve({edit})\n")
        } else {
            format!("def caller() -> int:\n    return {edit}\n")
        }
    }

    /// A Python workspace with its language engine, `main.py` as before every edit.
    async fn engine_server() -> TestResult<(tempfile::TempDir, RiftMcp)> {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("service.py"),
            "def serve(port: int) -> int:\n    return port\n",
        )?;
        fs::write(directory.path().join("main.py"), main_module(0))?;
        captured_python_traversal_metadata(directory.path())?;
        super::hermetic_workspace(
            directory.path(),
            "[server]\ntimeouts.index = '30s'\n\
             [languages.python.lsp]\nembedded = 'ty'\n\
             retry = { attempts = 2, delay = '1ms', delay_limit = '1ms' }\n",
        )?;
        let server = Box::pin(RiftMcp::build_settled(
            directory.path(),
            WorkspaceIndexLimits::default(),
        ))
        .await?;
        Ok((directory, server))
    }

    /// Edits `main.py` right before each look a read takes at the tree that `edits` accepts;
    /// it is told whether the look before found the tree of the publication. Counts the
    /// edits.
    fn edit_under_reads(
        server: &RiftMcp,
        root: &std::path::Path,
        edits: impl Fn(bool) -> bool + Send + Sync + 'static,
    ) -> Arc<std::sync::atomic::AtomicUsize> {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (counted, root) = (Arc::clone(&count), root.to_path_buf());
        let matched = std::sync::atomic::AtomicBool::new(false);
        server.force_capture(move |current| {
            if edits(matched.load(Ordering::SeqCst)) {
                let edit = counted.fetch_add(1, Ordering::SeqCst) + 1;
                fs::write(root.join("main.py"), main_module(edit))
                    .expect("the fixture's folder is writable");
            }
            let (tree, configuration) = captured_tree(&root, current)?;
            matched.store(tree.is_current(), Ordering::SeqCst);
            Ok((tree, configuration))
        });
        count
    }

    /// An edit at any point of an answer a language engine takes part in starts the answer
    /// over: the edges are those of the edited tree. The rounds put the edit before the first
    /// look at the tree, the second, and so on, until an answer ends before its edit.
    #[tokio::test]
    async fn an_edit_under_an_engine_starts_the_edges_over() -> TestResult {
        use std::sync::atomic::AtomicUsize;

        /// More looks than one answer takes at the tree.
        const LOOKS_MAX: usize = 64;

        let (directory, server) = engine_server().await?;
        let reads = Arc::clone(&current_publication(&server).await.reads);
        let caller = captured_traversal_seed(&reads, "caller")?;
        let serve = captured_traversal_seed(&reads, "serve")?;
        let looks_left = Arc::new(AtomicUsize::new(0));
        let left = Arc::clone(&looks_left);
        let edits = edit_under_reads(&server, directory.path(), move |_matched| {
            left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            }) == Ok(1)
        });
        for look in 1..=LOOKS_MAX {
            current_publication(&server)
                .await
                .engine_inventory
                .clear()
                .await;
            looks_left.store(look, Ordering::SeqCst);
            // Both symbols have edges of their own, so an edit can fall between them.
            let symbols = json!({"symbol": [caller, serve]});
            let answer = server
                .edges(Parameters(serde_json::from_value(symbols)?))
                .await?
                .0;
            let outgoing = serde_json::to_value(&answer.symbols[0].edges)?;
            assert_eq!(
                outgoing.to_string().contains(&serve),
                edits.load(Ordering::SeqCst) % 2 == 1,
                "look {look}: {outgoing}"
            );
            if looks_left.load(Ordering::SeqCst) > 0 {
                assert!(look > 2, "an edit fell into the answer");
                break;
            }
        }
        assert!(
            looks_left.load(Ordering::SeqCst) > 0,
            "the rounds reach the end of an answer"
        );
        server.engine_pool().await.shutdown().await;
        Ok(())
    }

    /// An edit at any point of a query a language engine takes part in starts the query over:
    /// a walk from one symbol and a read of every call both answer with the calls of the
    /// edited tree. The rounds put the edit before the first look at the tree, the second, and
    /// so on, until an answer ends before its edit; a second pass meets each look with the
    /// other of the two texts.
    #[tokio::test]
    async fn an_edit_under_an_engine_starts_a_query_over() -> TestResult {
        use std::sync::atomic::AtomicUsize;

        /// More looks than one query takes at the tree.
        const LOOKS_MAX: usize = 64;

        let (directory, server) = engine_server().await?;
        let caller = captured_traversal_seed(&current_publication(&server).await.reads, "caller")?;
        let looks_left = Arc::new(AtomicUsize::new(0));
        let left = Arc::clone(&looks_left);
        let edits = edit_under_reads(&server, directory.path(), move |_matched| {
            left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            }) == Ok(1)
        });
        for query in [
            format!("SELECT ?callee {{ <{caller}> :calls ?callee }}"),
            "SELECT ?caller ?callee { ?caller :calls ?callee }".to_owned(),
        ] {
            for parity in [0, 1] {
                if edits.load(Ordering::SeqCst) % 2 != parity {
                    looks_left.store(1, Ordering::SeqCst);
                    query_rows(&server, &query).await?;
                }
                let mut ended_before = None;
                for look in 1..=LOOKS_MAX {
                    current_publication(&server)
                        .await
                        .engine_inventory
                        .clear()
                        .await;
                    looks_left.store(look, Ordering::SeqCst);
                    let rows = query_rows(&server, &query).await?;
                    assert_eq!(
                        rows.is_some_and(|rows| rows > 0),
                        edits.load(Ordering::SeqCst) % 2 == 1,
                        "{query}, look {look}: {rows:?}"
                    );
                    if looks_left.load(Ordering::SeqCst) > 0 {
                        ended_before = Some(look);
                        break;
                    }
                }
                let ended_before = ended_before.ok_or("the rounds reach the end of a query")?;
                assert!(ended_before > 2, "{query}: an edit fell into the query");
            }
        }
        server.engine_pool().await.shutdown().await;
        Ok(())
    }

    /// Whether `answer` is refused as temporarily unavailable.
    fn refused_as_unavailable<T>(answer: &Result<T, crate::output::ToolFailure>) -> bool {
        matches!(
            answer,
            Err(crate::output::ToolFailure::Registered(failure, _))
                if failure.registered().slug() == errors::server::read_unavailable::SLUG
        )
    }

    /// A tree that moves under every attempt ends `edges` and `flows` with a failure, after the
    /// bounded attempts and within the readiness timeout.
    #[tokio::test]
    async fn edits_under_every_attempt_end_the_answer_in_time() -> TestResult {
        let (directory, server) = engine_server().await?;
        let reads = Arc::clone(&current_publication(&server).await.reads);
        let caller = captured_traversal_seed(&reads, "caller")?;
        let serve = captured_traversal_seed(&reads, "serve")?;
        // The look after one that matched is a look at the tree under the engine's answer.
        let edits = edit_under_reads(&server, directory.path(), |matched| matched);
        let limit = Duration::from_secs(30);
        for tool in ["edges", "flows"] {
            let before = edits.load(Ordering::SeqCst);
            let refused = if tool == "edges" {
                let params = serde_json::from_value(json!({"symbol": caller}))?;
                let read = server.edges(Parameters(params));
                refused_as_unavailable(&tokio::time::timeout(limit, read).await?)
            } else {
                let params = serde_json::from_value(json!({"from": caller, "to": serve}))?;
                let read = server.flows(Parameters(params));
                refused_as_unavailable(&tokio::time::timeout(limit, read).await?)
            };
            assert!(refused, "{tool}: no answer mixes two states");
            assert_eq!(
                edits.load(Ordering::SeqCst) - before,
                super::INDEX_CAPTURE_ATTEMPTS_MAX,
                "{tool}: each attempt met one edit"
            );
        }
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

    #[tokio::test]
    async fn an_install_without_a_lockfile_edit_waits_for_current_package_facts() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(
            root.join("pyproject.toml"),
            "[project]\nname = 'app'\nversion = '0.1.0'\n",
        )?;
        fs::write(
            root.join("uv.lock"),
            "version = 1\n[[package]]\nname = 'app'\nversion = '0.1.0'\nsource = { editable = '.' }\n",
        )?;
        let site = root.join(".venv/lib/python3.12/site-packages");
        fs::create_dir_all(&site)?;
        super::hermetic_workspace(
            root,
            "[source]\nexclude = ['.venv/**']\n[server]\ntimeouts.index = '1s'\n",
        )?;
        let assembled = unsupervised_server(root).await?;
        let server = &assembled.server;
        server.read_map("rift://map", OutputPolicy::All).await?;
        let distribution = site.join("greeting-1.0.0.dist-info");
        fs::create_dir_all(&distribution)?;
        fs::write(distribution.join("RECORD"), "greeting/__init__.py,,\n")?;
        assert!(
            current_publication(server)
                .await
                .reads
                .project_environment_moved()
        );
        let error = server
            .read_map("rift://map", OutputPolicy::All)
            .await
            .expect_err("the installation changed");
        let progress = server
            .index_status()
            .await
            .progress_text(|count| count.to_string());
        assert!(error.message.contains(&progress), "{error:?}");
        Ok(())
    }

    #[tokio::test]
    async fn an_unversioned_rebuild_failure_reports_its_cause_immediately() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        fail_rebuild_after_events(directory.path(), server, 1).await?;
        let error = tokio::time::timeout(UNWAITED_READ_MAX, run_search(server, "beacon"))
            .await?
            .expect_err("the failed edit must refuse the search");
        assert!(error.message.contains("injected failure"), "{error:?}");
        Ok(())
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

    /// On a current-thread runtime only blocking work starts a thread. Count
    /// that work on a fresh runtime so startup cannot leave an idle thread.
    #[test]
    fn the_map_reads_worktrees_without_a_blocking_thread() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        rift_history::fixture::commit_all(directory.path(), "introduce beacon");
        let setup = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut assembled = setup.block_on(unsupervised_server(directory.path()))?;
        let server = &mut assembled.server;
        setup.block_on(server.lexical_committed())?;
        let peers = assembled.context.peers.clone().ok_or("served checkout")?;
        for serving in [Some(peers), None] {
            server.peers = serving;
            let threads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let started = Arc::clone(&threads);
            let reader = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .on_thread_start(move || {
                    started.fetch_add(1, Ordering::Relaxed);
                })
                .build()?;
            let answer = reader.block_on(server.read_map("rift://map", OutputPolicy::All))?;
            let map: serde_json::Value =
                serde_json::from_str(&resource_json_text(&answer, "rift://map")?)?;
            assert_eq!(map["worktrees"][0]["state"]["state"], "indexed");
            assert_eq!(threads.load(Ordering::Relaxed), 0);
        }
        Ok(())
    }

    /// A tool must finish checking its addresses even when the repository writer
    /// and other database work have taken every blocking thread.
    #[test]
    fn tool_addresses_do_not_queue_behind_repository_writes() -> TestResult {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()?;
        runtime.block_on(async {
            let (_directory, assembled) = unsupervised_fixture().await?;
            assembled.server.lexical_committed().await?;
            let (occupied, ready) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let blocking = tokio::task::spawn_blocking(move || {
                let _ = occupied.send(());
                let _ = released.recv();
            });
            ready.await?;
            let mut request = CallToolRequestParams::new("search");
            let answer = tokio::time::timeout(
                Duration::from_secs(2),
                assembled.server.accepted_worktrees(&mut request),
            )
            .await;
            drop(release);
            blocking.await?;
            let (_, refused) = answer?.map_err(|error| format!("{error:?}"))?;
            assert!(refused.is_none());
            Ok(())
        })
    }

    /// The first snapshot is in memory. Keep the write a search needs at its
    /// gate, with a commit to analyze and syntax to save in the same database.
    async fn first_write_held()
    -> TestResult<(tempfile::TempDir, RiftMcp, Arc<StoreDouble>, HeldAnalysis)> {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        // A same-second Git entry can be racy. Windows has no status change
        // time to prove the file old enough to cache its syntax another way.
        rift_history::fixture::commit_settled(directory.path(), "introduce beacon", ["lib.rs"]);
        let (held, analysis) = HeldAnalysis::new();
        let double = StoreDouble::new();
        let gate = Arc::clone(&double);
        let assembled = RiftMcp::assemble(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            move |index, collection, cancellation, analyzer_revision| {
                gate.attach(index);
                LexicalLane::spawn_over(
                    gate,
                    crate::validation::lexical_double::UNBOUNDED,
                    collection,
                    cancellation,
                    analyzer_revision,
                )
            },
            Some(analysis),
        )
        .await?;
        let server = assembled.supervised().await;
        double.calls_within_bound(2).await?;
        Ok((directory, server, double, held))
    }

    #[tokio::test]
    async fn the_map_reads_the_snapshot_while_the_first_search_write_is_held() -> TestResult {
        let (_directory, server, double, _held) = Box::pin(first_write_held()).await?;
        let answer = tokio::time::timeout(UNWAITED_READ_MAX, mapped_rust_symbols(&server)).await;
        double.release_one();
        assert_eq!(answer.map_err(|_| "the map waited for search rows")??, 1);
        Ok(())
    }

    #[tokio::test]
    async fn history_and_syntax_wait_for_the_first_searchable_publication() -> TestResult {
        let (directory, server, double, mut held) = Box::pin(first_write_held()).await?;
        let source = fs::File::open(directory.path().join("lib.rs"))?;
        rift_history::GitIndexSource::open(directory.path())
            .and_then(|index| index.snapshot())
            .and_then(|snapshot| snapshot.blob("lib.rs", &source))
            .ok_or("lib.rs must have a proven blob to save its syntax on every platform")?;
        let path = rift_index::WorkspaceContentCache::repository_database_path(directory.path())?
            .ok_or("the checkout has a repository database")?;
        let db = rusqlite::Connection::open(path)?;
        let saved = || {
            db.query_row("SELECT count(*) FROM source_syntax", [], |row| {
                row.get::<_, i64>(0)
            })
        };
        // Give the unrequested fill its full two seconds of idle time.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let analysis = held.reached.as_ref().ok_or("the analysis gate")?.try_recv();
        let before = saved()?;
        let activity = server.request_activity();
        let reading = activity.begin();
        double.release_one();
        assert_eq!(
            (analysis, before),
            (Err(std::sync::mpsc::TryRecvError::Empty), 0)
        );
        server.lexical_committed().await?;
        // A request woken by that commit can outlast the fill's ordinary idle wait.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let analysis = held.reached.as_ref().ok_or("the analysis gate")?.try_recv();
        assert_eq!(
            (analysis, saved()?),
            (Err(std::sync::mpsc::TryRecvError::Empty), 0)
        );
        drop(reading);
        held.reached().await?;
        held.release();
        tokio::time::timeout(Duration::from_secs(10), async {
            while saved()? == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, rusqlite::Error>(())
        })
        .await
        .map_err(|_| "the first search write finished but no syntax was saved")??;
        Ok(())
    }

    #[tokio::test]
    async fn a_history_read_starts_the_fill_during_the_first_write() -> TestResult {
        let (_directory, server, double, mut held) = Box::pin(first_write_held()).await?;
        let _read = server.history.as_ref().ok_or("history enabled")?.awaited();
        held.reached().await?;
        held.release();
        double.release_one();
        server.lexical_committed().await?;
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

    pub(super) fn symbol_request(id: impl std::fmt::Display) -> TestResult<serde_json::Value> {
        Ok(json!({"symbol": rift_protocol::identity::SymbolAddress::parse(&id.to_string())?}))
    }

    /// A candidate read uses the accepted publication without waiting on history fill.
    async fn beacon_candidate(server: &RiftMcp) -> TestResult<String> {
        let published = current_publication(server).await;
        let id = captured_traversal_seed(&published.reads, "beacon")?;
        let request = symbol_request(&id)?;
        let params = serde_json::from_value(request.clone())?;
        let answer = tokio::time::timeout(
            UNWAITED_READ_MAX,
            server.symbols(Parameters(params), rmcp::model::Extensions::new()),
        )
        .await
        .map_err(|_| "a history read waits on no fill")??
        .0;
        let [
            rift_protocol::mcp_symbol::SymbolEntry {
                symbol, sources, ..
            },
        ] = answer.symbols.as_slice()
        else {
            return Err("canonical beacon must be found".into());
        };
        assert_eq!(
            symbol.as_str(),
            request["symbol"].as_str().ok_or("public address")?
        );
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].line, Some(1));
        let source = &sources[0].source;
        assert_eq!(
            source.target(),
            &rift_protocol::identity::SourceTarget::Path("lib.rs".into())
        );
        let range = source.range().ok_or("beacon range")?;
        assert_eq!(
            (range.start, range.end),
            (0, "pub fn beacon() {}".len() as u64)
        );
        Ok(id)
    }

    /// How many commits introduced `id`, as the graph reads its history.
    async fn introductions(server: &RiftMcp, id: &str) -> TestResult<usize> {
        let query = rift_protocol::query::QueryParams {
            query: format!("SELECT ?revision {{ <{id}> :introducedIn ?revision }}"),
            ..Default::default()
        };
        let answer = server
            .graph_query(query)
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        let rift_protocol::query::QueryReadResult::Results(result) = answer else {
            return Err(format!("history query answered {answer:?}").into());
        };
        let rift_protocol::query::QueryAnswer::Bindings { bindings, .. } = result.answer else {
            return Err("history query bindings".into());
        };
        Ok(bindings.len())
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

        let id = beacon_candidate(&server).await?;
        let search: SearchParams = serde_json::from_value(json!({"query": "beacon"}))?;
        let searched = tokio::time::timeout(
            UNWAITED_READ_MAX,
            server.answered_search(Parameters(search)),
        )
        .await
        .map_err(|_| "a search waits on no fill")??
        .0;

        assert!(!searched.results.is_empty(), "{searched:#?}");

        held.release();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while introductions(&server, &id).await? != 1 {
            if tokio::time::Instant::now() >= deadline {
                return Err("the store never caught up with the served commit".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// A history query waits for the fill and answers as the first request of its server: no
    /// other read has attached the store to the publication before it.
    #[tokio::test]
    async fn a_history_query_answers_as_the_first_request_of_a_server() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        captured_rust_traversal_metadata(directory.path())?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "[server]\ntimeouts.index = '30s'\n")?;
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
        let id = captured_traversal_seed(&current_publication(&server).await.reads, "beacon")?;

        let (introduced, ()) = tokio::join!(Box::pin(introductions(&server, &id)), async {
            tokio::task::yield_now().await;
            held.release();
        });

        assert_eq!(introduced?, 1);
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

    /// Assembly answers while the native watcher is still starting, and a change made
    /// before the watcher runs reaches the next read through the read's own tree capture.
    #[tokio::test]
    async fn assembly_does_not_wait_for_the_watcher_and_a_read_sees_an_edit_before_it() -> TestResult
    {
        // The watcher is held until the end of the test, so an assembly that waits for it never
        // answers. The limit only ends such a run and measures no speed.
        const HUNG: Duration = Duration::from_secs(30);
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        let (started, started_signal) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let held_watch =
            move |root: &std::path::Path, validation: &Arc<crate::validation::IndexValidation>| {
                let _ = started.send(());
                let _ = released.recv();
                unwatched(root, validation)
            };
        let assembled = tokio::time::timeout(
            HUNG,
            RiftMcp::assemble_settled(
                super::absolute_root(directory.path())?,
                WorkspaceIndexLimits::default(),
                None,
                crate::identity::BuildCheckout::Unversioned,
                held_watch,
                LexicalLane::spawn,
                None,
            ),
        )
        .await
        .map_err(|_| "assembly waited for the watcher")??;
        let server = assembled.supervised().await;
        tokio::time::timeout(HUNG, started_signal)
            .await
            .map_err(|_| "the watcher never started")??;
        server.lexical_committed().await?;

        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn beacon() {}\npub fn latecomer() {}\n",
        )?;
        let answer = searched(&server, json!({"query": "latecomer", "target": "symbol"})).await?;
        assert_eq!(answer.results.len(), 1, "{answer:#?}");
        release.send(())?;
        stop_index_work(&server).await?;
        Ok(())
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
            (crate::index_management::SyncMode::Initial, None),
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
                rift_protocol::search::SearchHitTarget::Symbol { symbol } => symbol.name.as_str(),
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
                    rift_protocol::search::SearchHitTarget::Symbol { symbol } => {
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
        .map_err(|_| "the commit search did not become ready")??
        .0)
    }

    #[tokio::test]
    async fn a_commit_search_includes_a_new_head_without_a_watch_event() -> TestResult {
        commit_search_after_unwatched_ref_change(false).await
    }

    #[tokio::test]
    async fn a_commit_search_includes_a_new_release_without_a_watch_event() -> TestResult {
        commit_search_after_unwatched_ref_change(true).await
    }

    async fn retrieved_history_generation(server: &RiftMcp) -> TestResult<(String, u64)> {
        let params = serde_json::from_value(json!({"target":"commit", "query":"beacon"}))?;
        let result = Box::pin(server.retrieval_response(
            params,
            None,
            0,
            crate::transport::ANSWER_BYTES_MAX,
        ))
        .await?;
        let evidence = result
            .meta
            .and_then(|mut meta| meta.0.remove(super::candidates::RETRIEVAL_HISTORY_KEY))
            .ok_or("commit retrieval must identify the snapshot")?;
        Ok(serde_json::from_value(evidence)?)
    }

    async fn commit_search_after_unwatched_ref_change(selective: bool) -> TestResult {
        use rift_history::fixture::{commit_all, git, init};

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        let configuration = if selective {
            "[providers.history]\nstrategy = 'selective'\nreleases = ['v*']\n"
        } else {
            ""
        };
        super::hermetic_workspace(root, configuration)?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        commit_all(root, "first beacon");
        if selective {
            git(root, &["tag", "v1.0.0"]);
            git(root, &["pack-refs", "--all"]);
            git(root, &["commit", "--allow-empty", "-qm", "second beacon"]);
        }
        let server = RiftMcp::assemble_settled(
            super::absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await?
        .supervised()
        .await;
        wait_for_complete_publication(&server).await?;
        assert_eq!(beacon_commits(&server).await?.results.len(), 1);
        let (store, before) = retrieved_history_generation(&server).await?;
        let epoch = server.validation.observed_epoch();

        if selective {
            git(root, &["tag", "-am", "release beacon", "v2.0.0"]);
        } else {
            git(root, &["commit", "--allow-empty", "-qm", "second beacon"]);
        }
        let answer = beacon_commits(&server).await?;
        assert_eq!(answer.results.len(), 2, "{answer:#?}");
        let (same_store, after) = retrieved_history_generation(&server).await?;
        assert_eq!(store, same_store);
        assert!(after > before);
        let head = rift_history::Repository::open(root)?
            .resolve("HEAD")?
            .commit_id();
        assert!(answer.results.iter().any(|hit| {
            matches!(&hit.hit, rift_protocol::read::SearchHitTarget::Commit { commit } if commit.revision.0 == head)
        }), "{answer:#?}");
        if selective {
            git(root, &["tag", "-d", "v1.0.0"]);
            let answer = beacon_commits(&server).await?;
            let [hit] = answer.results.as_slice() else {
                return Err(
                    format!("only the remaining release is searchable: {answer:#?}").into(),
                );
            };
            assert!(
                matches!(&hit.hit, rift_protocol::read::SearchHitTarget::Commit { commit } if commit.revision.0 == head)
            );
        }
        assert_eq!(server.validation.observed_epoch(), epoch);
        Ok(())
    }

    /// A workspace ready for reads while its history worker is held on the first commit.
    async fn server_with_history_held() -> TestResult<(tempfile::TempDir, RiftMcp, HeldAnalysis)> {
        server_with_commits_held(1).await
    }

    /// As [`server_with_history_held`], over `commits` commits that each edit `beacon`.
    async fn server_with_commits_held(
        commits: usize,
    ) -> TestResult<(tempfile::TempDir, RiftMcp, HeldAnalysis)> {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        rift_history::fixture::commit_all(directory.path(), "introduce beacon");
        for step in 1..commits {
            fs::write(
                directory.path().join("lib.rs"),
                format!("pub fn beacon() {{ {step}; }}\n"),
            )?;
            rift_history::fixture::commit_all(directory.path(), &format!("grow beacon {step}"));
        }
        let (mut held, gate) = HeldAnalysis::new();
        let assembled = RiftMcp::assemble_settled(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            Some(gate),
        )
        .await?;
        let server = assembled.supervised().await;
        wait_for_complete_publication(&server).await?;
        {
            let _read = server.history.as_ref().ok_or("history enabled")?.awaited();
            held.reached().await?;
        }
        let map = server.read_map("rift://map", OutputPolicy::All).await?;
        assert!(!map.contents.is_empty());
        Ok((directory, server, held))
    }

    #[tokio::test]
    async fn a_commit_search_waits_until_the_history_fill_lands() -> TestResult {
        let (_directory, server, held) = server_with_history_held().await?;
        let params = serde_json::from_value(json!({"target":"commit", "query":"beacon"}))?;
        let mut read = Box::pin(server.answered_search(Parameters(params)));
        tokio::select! {
            _ = &mut read => return Err("a held history fill must keep the read waiting".into()),
            () = tokio::time::sleep(Duration::from_millis(100)) => {},
        }
        held.release();
        let answer = read.await?.0;
        assert_eq!(answer.results.len(), 1);
        Ok(())
    }

    /// The fill would pause for the counted rebuild, for longer than this search waits.
    #[tokio::test]
    async fn a_commit_search_waits_for_no_rebuild_the_history_fill_gives_way_to() -> TestResult {
        let (_directory, server, held) = server_with_commits_held(2).await?;
        let _rebuilding = server.lanes.gate.rebuilding();
        held.release();
        assert_eq!(beacon_commits(&server).await?.results.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_commit_service_answers_while_the_first_text_write_is_held() -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryReadResult};

        let (_directory, server, double, mut held) = Box::pin(first_write_held()).await?;
        wait_for_complete_publication(&server).await?;
        let _awaited = server.history.as_ref().ok_or("history enabled")?.awaited();
        held.reached().await?;
        held.release();
        let request = serde_json::from_value(json!({
            "query": "SELECT ?message { SERVICE :search { ?hit :query 'beacon'; :target 'commit'; :hit ?entry . ?entry :commit ?commit . ?commit :message ?message } }"
        }))?;
        let result = tokio::time::timeout(
            UNWAITED_READ_MAX,
            Box::pin(server.search_query(Parameters(request))),
        )
        .await;
        double.release_one();
        let output = result.map_err(|_| "commit service waited for text")??.0;
        let QueryReadResult::Results(answer) = output.result else {
            return Err("commit service unavailable".into());
        };
        let QueryAnswer::Bindings { bindings, .. } = answer.answer else {
            return Err("expected commit bindings".into());
        };
        assert_eq!(bindings.len(), 1);
        assert!(serde_json::to_string(&bindings)?.contains("introduce beacon"));
        Ok(())
    }

    #[tokio::test]
    async fn a_commit_search_deadline_reports_the_held_history_fill() -> TestResult {
        let (_directory, server, double, mut held) = Box::pin(first_write_held()).await?;
        wait_for_complete_publication(&server).await?;
        {
            let _read = server.history.as_ref().ok_or("history enabled")?.awaited();
            held.reached().await?;
        }
        let status = server.index_status().await;
        assert!(status.indexing, "the first lexical write is held");
        let progress = status.progress_text(|count| count.to_string());
        let params: SearchParams =
            serde_json::from_value(json!({"target":"commit", "query":"beacon"}))?;
        let failure = super::LIST_DEADLINE
            .scope(
                RequestDeadline::starting(Duration::from_millis(100)),
                server.answered_search(Parameters(params.clone())),
            )
            .await
            .err()
            .ok_or("the held history fill outlasts the read deadline")?;
        let super::ToolFailure::Registered(failure, _) = failure else {
            return Err("a history deadline returns a registered failure".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        assert!(failure.to_string().contains(&progress), "{failure:?}");
        assert!(
            failure.to_string().contains("history 0/1 commits"),
            "{failure:?}"
        );
        let budget = server.readiness_timeout().await;
        let arrived = tokio::time::Instant::now() + Duration::from_millis(100) - budget;
        let Err(refusal) = Box::pin(server.timed_request(
            arrived,
            "search",
            server.answered_search(Parameters(params)),
        ))
        .await
        else {
            return Err("the held history fill outlasts the request's index time".into());
        };
        assert!(
            refusal.to_string().contains("history 0/1 commits"),
            "{refusal:?}"
        );
        held.release();
        let answer = beacon_commits(&server).await;
        double.release_one();
        assert_eq!(answer?.results.len(), 1);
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
        let request = json!({"change": {"from": {"revision": "HEAD"}, "to": {}}});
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

        let committed: SearchParams = serde_json::from_value(
            json!({"change": {"from": {"revision": "HEAD"}, "to": {"revision": "HEAD"}}}),
        )?;
        let answer = server.answered_search(Parameters(committed)).await?.0;
        assert!(
            answer.warnings.is_empty(),
            "a committed head reads no publication: {answer:#?}"
        );
        Ok(())
    }

    /// Commit and staged reads answer beside a recorded failure of the current files.
    #[tokio::test]
    async fn commit_reads_answer_after_the_current_build_failed() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        let source = "pub fn beacon() { lantern(); }\npub fn lantern() {}\n";
        fs::write(root.join("lib.rs"), source)?;
        super::hermetic_workspace(root, "")?;
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='workspace_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        rift_history::fixture::commit_all(root, "introduce beacon");
        let assembled = unsupervised_server(root).await?;
        let server = &assembled.server;
        let reads = current_publication(server).await;
        let beacon = captured_traversal_seed(&reads.reads, "beacon")?;
        let lantern = captured_traversal_seed(&reads.reads, "lantern")?;
        fail_rebuild_after_events(root, server, 1).await?;

        let checked = async {
            let deadline = server.request_deadline().await;
            let phase = super::wire::ErrorPhase::Read;
            let resolved = server
                .published_for_answer(phase, deadline, super::StoreRead::Unread)
                .await?;
            assert!(resolved.current_tree_refusal.is_some());
            assert!(
                server
                    .published_workspace(phase, deadline, super::StoreRead::Unread)
                    .await
                    .is_err()
            );
            for selected in [
                json!({"context": "revision=HEAD"}),
                json!({"source": "rift://source?namespace=local&cached=true&path=lib.rs"}),
            ] {
                let mut params = selected;
                params["symbol"] = json!(beacon);
                params["include"] = json!([]);
                let params = serde_json::from_value(params)?;
                let symbols = server
                    .symbols(Parameters(params), rmcp::model::Extensions::new())
                    .await?;
                assert_eq!(symbols.0.symbols[0].sources.len(), 1);
            }
            let params = serde_json::from_value(json!({
                "symbol": beacon, "context": "revision=HEAD"
            }))?;
            let edges = server.edges(Parameters(params)).await?.0;
            assert!(serde_json::to_string(&edges)?.contains(&lantern));
            let params = serde_json::from_value(json!({
                "from": beacon, "to": lantern, "context": "revision=HEAD"
            }))?;
            let flows = server.flows(Parameters(params)).await?.0;
            assert!(matches!(
                flows,
                rift_protocol::mcp_flows::FlowsToolResult::Flows { flows, .. } if !flows.is_empty()
            ));
            let commit = rift_history::Repository::open(root)?
                .resolve("HEAD")?
                .commit_id();
            let params = serde_json::from_value(json!({
                "query": "beacon", "revision": rift_protocol::revision::Revision::commit(&commit)?
            }))?;
            let search = server.answered_search(Parameters(params)).await?.0;
            assert!(!search.results.is_empty());
            let query = "SELECT ?symbol { ?symbol a :Symbol; :name 'beacon' }";
            let (bindings, _) = answer_at_head(server, query).await?;
            assert!(bindings.to_string().contains("beacon"), "{bindings}");
            assert!(run_search(server, "lantern").await.is_err());
            for (revision, answers) in [
                (
                    Some(rift_protocol::revision::Revision::commit(&commit)?),
                    true,
                ),
                (Some(rift_protocol::revision::Revision::staged()), true),
                (None, false),
            ] {
                let mut asked = json!({"query": "lantern", "target": "symbol", "scope": "local"});
                if let Some(revision) = revision {
                    asked["revision"] = json!(revision);
                }
                let request = CallToolRequestParams::new("search_retrieval")
                    .with_arguments(arguments(&asked)?);
                let answered = Box::pin(server.search_retrieval_call(request)).await?;
                let rmcp::model::CallToolResponse::Complete(result) = answered else {
                    return Err("the search completes".into());
                };
                assert_eq!(result.is_error != Some(true), answers, "{result:?}");
                let rows = serde_json::to_string(&result.structured_content)?;
                assert!(!answers || rows.contains("lantern"), "{rows}");
            }
            Ok(())
        };
        Box::pin(server.under_one_deadline(checked)).await
    }

    /// The Rust symbols `rift://map` counts.
    async fn mapped_rust_symbols(server: &RiftMcp) -> TestResult<serde_json::Value> {
        let answer = server.read_map("rift://map", OutputPolicy::All).await?;
        let map: serde_json::Value =
            serde_json::from_str(&resource_json_text(&answer, "rift://map")?)?;
        let rust = map["languages"]
            .as_array()
            .and_then(|languages| {
                languages
                    .iter()
                    .find(|language| language["language"] == "rust")
            })
            .ok_or("the map reports Rust")?;
        Ok(rust["symbols"].clone())
    }

    /// A recorded rebuild failure refuses the map of a Git workspace, whose counts are those
    /// of the tree before the edit, and the next publication answers it with the new counts.
    #[tokio::test]
    async fn the_map_refuses_after_a_failed_rebuild_until_the_next_publication() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        rift_history::fixture::commit_all(directory.path(), "introduce beacon");
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        assert_eq!(mapped_rust_symbols(server).await?, 1);

        fail_rebuild_after_events(directory.path(), server, 1).await?;
        let read = server.read_map("rift://map", OutputPolicy::All);
        let refusal = tokio::time::timeout(UNWAITED_READ_MAX, read)
            .await
            .map_err(|_| "a map read under a recorded failure must not wait")?
            .expect_err("the map of the tree before the edit must not answer");
        assert!(
            format!("{refusal:?}").contains("injected failure"),
            "{refusal:?}"
        );

        let request = server.validation.take_pending();
        let outcome = rebuild_workspace(&assembled.context, request, workspace_capture()).await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        assert_eq!(mapped_rust_symbols(server).await?, 2);
        Ok(())
    }

    /// A request capture refuses while an import root the publication observed has another
    /// kind on disk: the publication resolved the package against the old one, so the read
    /// waits for the rebuild that observes the new one.
    #[tokio::test]
    async fn a_request_capture_refuses_after_an_import_root_moves() -> TestResult {
        let directory = tempfile::tempdir()?;
        import_root_workspace(directory.path())?;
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
        assert!(
            !server.tree_matches(&resolved_tree(&current)).await?,
            "an answer compared with that tree is read again"
        );
        Ok(())
    }

    /// A read that finds an import root of another kind on disk waits for the rebuild that
    /// observes it, and answers from that publication. No watch reports the new folder, so
    /// the read itself asks for the rebuild.
    #[tokio::test]
    async fn a_read_after_an_import_root_moved_answers_from_the_rebuild() -> TestResult {
        let directory = tempfile::tempdir()?;
        import_root_workspace(directory.path())?;
        let server = RiftMcp::assemble_settled(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await?
        .supervised()
        .await
        .with_settled_dependency_context()
        .await;
        let entry = rift_protocol::read::ProjectPath("src".to_owned());
        let earlier = current_publication(&server).await;
        assert_eq!(earlier.reads.build_paths().get(&entry), Some(&None));
        fs::create_dir(directory.path().join("src"))?;

        let answer = search_symbols(&server, "serve").await?;

        assert!(!answer.results.is_empty(), "{answer:?}");
        assert_eq!(
            current_publication(&server)
                .await
                .reads
                .build_paths()
                .get(&entry),
            Some(&Some(rift_index::ArchiveMemberKind::Directory))
        );
        Ok(())
    }

    /// A rebuild that is superseded publishes nothing the read could compare. However many
    /// are, the read keeps waiting, and answers from the publication that follows them.
    #[tokio::test]
    async fn superseded_rebuilds_leave_a_read_of_a_moved_import_root_waiting() -> TestResult {
        let directory = tempfile::tempdir()?;
        import_root_workspace(directory.path())?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        // As in `a_rebuild_superseded_by_a_late_report_leaves_the_read_waiting`.
        server.known_dependency_context().await;
        fs::create_dir(directory.path().join("src"))?;

        let mut waiting = Box::pin(search_symbols(server, "serve"));
        for round in 0..=super::INDEX_CAPTURE_ATTEMPTS_MAX {
            // Long enough for the read to capture the tree and wait again.
            let waited = tokio::time::timeout(Duration::from_millis(200), &mut waiting).await;
            assert!(waited.is_err(), "round {round}: {waited:?}");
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
            assert_eq!(outcome, RebuildOutcome::Superseded, "round {round}");
        }

        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            workspace_capture(),
        )
        .await?;
        assert_ne!(outcome, RebuildOutcome::Superseded);
        let answer = tokio::time::timeout(UNWAITED_READ_MAX, waiting)
            .await
            .map_err(|_| "the publication must wake the read")??;
        assert!(!answer.results.is_empty(), "{answer:?}");
        Ok(())
    }

    /// Writes a Python package whose build backend also looks for a `src` folder, which the
    /// workspace does not hold.
    fn import_root_workspace(root: &std::path::Path) -> TestResult {
        fs::create_dir(root.join("beacon"))?;
        fs::write(
            root.join("beacon/__init__.py"),
            "def serve():\n    return 1\n",
        )?;
        fs::write(
            root.join("pyproject.toml"),
            "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n",
        )?;
        super::hermetic_workspace(root, "")?;
        Ok(())
    }

    /// A checkout the watch has not reported leaves the observed epoch as it was: the
    /// publication is not taken for the index of the new commit, and its rebuild is asked for.
    #[tokio::test]
    async fn an_unreported_checkout_is_not_the_served_index() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        super::hermetic_workspace(root, "")?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::init(root);
        rift_history::fixture::commit_all(root, "one function");
        fs::write(
            root.join("lib.rs"),
            "pub fn beacon() {}\npub fn lantern() {}\n",
        )?;
        rift_history::fixture::commit_all(root, "two functions");
        rift_history::fixture::git(root, &["checkout", "-q", "--detach", "HEAD~1"]);
        let assembled = unsupervised_server(root).await?;
        let server = &assembled.server;
        let (epoch, _) = server.live_index().await.ok_or("the index is live")?;

        rift_history::fixture::git(root, &["checkout", "-q", "--detach", "HEAD@{1}"]);
        assert_eq!(server.indexed().await.0, epoch, "nothing reported the move");
        assert!(server.live_index().await.is_none());
        assert!(
            server.validation.observed_epoch() > epoch,
            "a rebuild is asked"
        );
        assert!(
            !server
                .validation
                .take_pending()
                .work
                .covers_whole_workspace(),
            "the rebuild names the changed file"
        );
        Ok(())
    }

    /// Publishes the tree of `server` over another base, where a comparison is expected and
    /// `HEAD` is not held.
    async fn publish_over_a_new_base(
        server: &RiftMcp,
    ) -> TestResult<Arc<rift_server::ReadService>> {
        let mut next = stable_candidate(&server.root, server.validation.observed_epoch())?;
        crate::validation::tests::compare_with_head(&server.root, &next.reads)?;
        let folded = Arc::new(next.reads.workspace_index().folded(&|| false)?);
        let relaid = next.reads.relaid_as(&folded, &|| false)?;
        let reads = Arc::new(relaid.ok_or("the fold has the same rules")?);
        let published = Arc::get_mut(&mut next).ok_or("the candidate is held once")?;
        published.reads = Arc::clone(&reads);
        server.published.write().await.current = next;
        Ok(reads)
    }

    /// `change` and a search of changes wait for the commit under preparation: this one goes
    /// on once a comparison waits for it, and is cancelled when none does.
    #[tokio::test]
    async fn comparisons_wait_for_the_commit_under_preparation() -> TestResult {
        const PREPARATION_MAX: std::time::Duration = std::time::Duration::from_secs(20);
        for searches in [false, true] {
            let directory = tempfile::tempdir()?;
            let root = fs::canonicalize(directory.path())?;
            super::hermetic_workspace(&root, "")?;
            fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
            rift_history::fixture::init(&root);
            rift_history::fixture::commit_all(&root, "one function");
            fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
            let assembled = unsupervised_server(&root).await?;
            let server = &assembled.server;
            let reads = publish_over_a_new_base(server).await?;

            let begun = Arc::new(tokio::sync::Notify::new());
            let begins = Arc::clone(&begun);
            let preparing = tokio::task::spawn_blocking(move || {
                let until = std::time::Instant::now() + PREPARATION_MAX;
                reads.prepare_commit(&|| {
                    begins.notify_one();
                    while !reads.is_comparison_waiting() {
                        if std::time::Instant::now() > until {
                            return true;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    false
                })
            });
            tokio::time::timeout(PREPARATION_MAX, begun.notified()).await?;
            if searches {
                let request = json!({"change": {"from": {"revision": "HEAD"}, "to": {}}});
                let request: SearchParams = serde_json::from_value(request)?;
                Box::pin(server.answered_search(Parameters(request))).await?;
            } else {
                let request = serde_json::from_value(json!({"from": "revision=HEAD"}))?;
                Box::pin(server.change(Parameters(request))).await?;
            }
            tokio::time::timeout(PREPARATION_MAX * 2, preparing).await???;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_comparison_discovers_its_commit_before_the_reply_clock_starts() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        super::hermetic_workspace(
            &root,
            "[server]\nlimits.cpu = 1\ntimeouts.change = '300ms'\n",
        )?;
        rift_history::fixture::init(&root);
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(&root, "beacon");
        fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
        rift_history::fixture::commit_all(&root, "lantern");
        let assembled = unsupervised_server(&root).await?;
        let mut server = assembled.server.clone();
        // Take the only read permit as soon as the reply clock starts.
        // Discovery needs that permit to find which commit to prepare.
        server.hold_tool_workers = true;
        let change = serde_json::from_value(json!({
            "from": {"revision":"HEAD~1"}, "to": {"revision":"HEAD"}
        }))?;
        let (_, awaited, _) = server
            .timed_request(tokio::time::Instant::now(), "change", async {
                let deadline = server.request_deadline().await;
                server.comparison_workspace(&change, deadline).await
            })
            .await??;
        assert!(awaited.is_some(), "the comparison waits for HEAD");
        Ok(())
    }

    #[tokio::test]
    async fn stored_answers_keep_search_running_after_the_reply_timeout() -> TestResult {
        Box::pin(comparison_after_timeout(false)).await
    }

    #[tokio::test]
    async fn stored_answers_stop_after_timeout_when_the_proxy_client_leaves() -> TestResult {
        Box::pin(comparison_after_timeout(true)).await
    }

    async fn comparison_after_timeout(disconnect: bool) -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        super::hermetic_workspace(
            &root,
            "[server.timeouts]\nchange = '300ms'\nsearch = '300ms'\n",
        )?;
        rift_history::fixture::init(&root);
        for name in ["beacon", "lantern"] {
            fs::write(root.join("lib.rs"), format!("pub fn {name}() {{}}\n"))?;
            rift_history::fixture::commit_all(&root, name);
        }
        fs::write(root.join("lib.rs"), "pub fn lighthouse() {}\n")?;
        let assembled = unsupervised_server(&root).await?;
        let server = &assembled.server;
        let reads = publish_over_a_new_base(server).await?;
        let (started, begun) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let held = Arc::clone(&reads);
        let preparing = tokio::task::spawn_blocking(move || hold_preparation(&held, started, wait));
        let watchdog = Duration::from_secs(10);
        tokio::time::timeout(watchdog, begun).await??;
        let (left, right) = tokio::io::duplex(64 * 1024);
        let (serving, client) = tokio::join!(
            Box::pin(server.clone().serve(left)),
            Box::pin(().serve(right))
        );
        let (serving, client) = (serving?, client?);
        let (mut client, proxy, request) = if disconnect {
            let (client, proxy) =
                crate::proxy::proxied_client(&root, server.identity.clone(), client, vec![])
                    .await
                    .map_err(|error| error.to_string())?;
            (
                client,
                Some(proxy),
                CallToolRequestParams::new("change").with_arguments(arguments(&json!({
                    "from":"revision=HEAD~1", "to":"revision=HEAD"
                }))?),
            )
        } else {
            (
                client,
                None,
                CallToolRequestParams::new("search_retrieval").with_arguments(arguments(&json!({
                    "change":{"from":{"revision":"HEAD~1"},"to":{"revision":"HEAD"}}
                }))?),
            )
        };

        // Advance the reply clock only after the comparison has taken its place.
        tokio::time::pause();
        let reply = {
            let mut answer = Box::pin(client.call_tool(request));
            let until = std::time::Instant::now() + watchdog;
            while server.validation.comparisons.is_empty() {
                assert!(
                    std::time::Instant::now() < until,
                    "comparison never started"
                );
                tokio::select! {
                    result = &mut answer => panic!("no comparison waiting: {result:?}"),
                    () = tokio::task::yield_now() => {}
                }
            }
            tokio::time::advance(Duration::from_millis(310)).await;
            tokio::time::resume();
            tokio::time::timeout(watchdog, answer).await??
        };
        assert_eq!(reply.is_error, Some(true), "{reply:?}");
        assert!(
            serde_json::to_string(&reply)?.contains("server.timeouts."),
            "{reply:?}"
        );
        assert!(reads.is_comparison_waiting());
        if let Some(proxy) = proxy {
            client.close().await?;
            tokio::time::timeout(watchdog, proxy).await???;
            tokio::time::timeout(watchdog, async {
                while reads.is_comparison_waiting() {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }
        release.send(())?;
        preparing.await??;
        server.validation.comparisons.close();
        tokio::time::timeout(watchdog, server.validation.comparisons.wait()).await?;
        let cache = root.join(".git/.rift/cache");
        let count: i64 = rusqlite::Connection::open(cache)?.query_row(
            "SELECT count(*) FROM answers",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, i64::from(!disconnect));
        drop((client, serving));
        Ok(())
    }

    fn hold_preparation(
        reads: &rift_server::ReadService,
        started: tokio::sync::oneshot::Sender<()>,
        wait: std::sync::mpsc::Receiver<()>,
    ) -> Result<(), rift_error::RiftError> {
        let gate = std::sync::Mutex::new(Some((started, wait)));
        reads.prepare_commit(&|| {
            if let Some((started, wait)) = gate.lock().expect("gate").take() {
                let _ = started.send(());
                return wait.recv_timeout(Duration::from_secs(30)).is_err();
            }
            false
        })
    }

    #[tokio::test]
    async fn stored_answers_keep_waiting_for_a_commit_after_the_reply_timeout() -> TestResult {
        let watchdog = Duration::from_secs(10);
        let tool = "change";
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        super::hermetic_workspace(&root, "[server.timeouts]\nchange = '300ms'\n")?;
        rift_history::fixture::init(&root);
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(&root, "beacon");
        fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
        rift_history::fixture::commit_all(&root, "lantern");
        fs::write(root.join("lib.rs"), "pub fn lighthouse() {}\n")?;
        let assembled = unsupervised_server(&root).await?;
        let server = &assembled.server;
        let reads = publish_over_a_new_base(server).await?;
        let (begins, begun) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let held = Arc::clone(&reads);
        let preparing = tokio::task::spawn_blocking(move || {
            let gate = std::sync::Mutex::new(Some((begins, released)));
            held.prepare_commit(&|| {
                if let Some((begins, released)) = gate.lock().expect("preparation gate").take() {
                    let _ = begins.send(());
                    return released.recv_timeout(watchdog).is_err();
                }
                false
            })
        });
        tokio::time::timeout(watchdog, begun).await??;

        // Discovery marks HEAD as awaited before the cache lookup. Only a
        // registered comparison owns that wait independently of the reply.
        tokio::time::pause();
        let start = tokio::time::Instant::now();
        let request =
            serde_json::from_value(json!({"from":"revision=HEAD~1","to":"revision=HEAD"}))?;
        let mut reply = Box::pin(server.timed_request(
            start,
            tool,
            Box::pin(server.change(Parameters(request))),
        ));
        let until = std::time::Instant::now() + watchdog;
        while server.validation.comparisons.is_empty() {
            assert!(
                std::time::Instant::now() < until,
                "comparison never started"
            );
            tokio::select! {
                _ = &mut reply => panic!("reply before the comparison started"),
                () = tokio::task::yield_now() => {}
            }
        }
        assert!(reads.is_comparison_waiting());
        tokio::time::advance(Duration::from_millis(300)).await;
        tokio::time::resume();
        let refusal = tokio::time::timeout(watchdog, reply)
            .await?
            .map(drop)
            .expect_err("late change");
        let waiting = reads.is_comparison_waiting();
        release.send(())?;
        preparing.await??;
        assert!(
            refusal
                .to_string()
                .contains(&format!("server.timeouts.{tool}")),
            "{refusal}"
        );
        assert!(
            waiting,
            "{tool} stopped waiting for the commit at the reply timeout"
        );
        tokio::time::timeout(watchdog, async {
            while reads.is_comparison_waiting() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let db = rusqlite::Connection::open_with_flags(
            root.join(".git/.rift/cache"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM answers", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    /// The comparison of a request whose client has gone ends, and frees its read worker.
    #[tokio::test]
    async fn a_comparison_ends_with_its_request() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        super::hermetic_workspace(&root, "")?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "one function");
        let assembled = unsupervised_server(&root).await?;
        let server = &assembled.server;
        for has_gone in [false, true] {
            let ended = tokio_util::sync::CancellationToken::new();
            if has_gone {
                ended.cancel();
            }
            let request = serde_json::from_value(json!({"from": "revision=HEAD"}))?;
            let compared = Box::pin(server.change(Parameters(request)));
            let answer = crate::blocking::answering(ended.clone(), compared).await;
            assert_eq!(answer.is_err(), has_gone);

            let request = json!({"change": {"from": {"revision": "HEAD"}, "to": {}}});
            let request: SearchParams = serde_json::from_value(request)?;
            let change = request.change.clone().ok_or("a comparison")?;
            let params = (request, super::SearchRows::Page);
            let compared = Box::pin(server.change_search(params, change));
            let answer = crate::blocking::answering(ended, compared).await;
            assert_eq!(answer.is_err(), has_gone);
        }
        Ok(())
    }

    /// A comparison that names a commit waits for it from its start, also while the build of
    /// a save holds back its publication. One of saved files alone waits for no commit.
    #[tokio::test]
    async fn a_comparison_awaits_its_commit_while_a_save_is_built() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        super::hermetic_workspace(&root, "[server]\ntimeouts.index = '1s'\n")?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "one function");
        let assembled = unsupervised_server(&root).await?;
        let server = &assembled.server;
        let reads = Arc::clone(&server.published.read().await.current.reads);
        // Nothing rebuilds here, so each comparison waits for this save until its deadline.
        fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;

        for (revision, awaits) in [(json!({"revision": "HEAD"}), true), (json!({}), false)] {
            for searches in [false, true] {
                let from = revision.clone();
                let compared = async {
                    let refused = if searches {
                        let params: SearchParams =
                            serde_json::from_value(json!({"change": {"from": from, "to": {}}}))?;
                        let change = params.change.clone().ok_or("a comparison")?;
                        let params = (params, super::SearchRows::Page);
                        Box::pin(server.change_search(params, change))
                            .await
                            .is_err()
                    } else {
                        let mut request = json!({});
                        if awaits {
                            request["from"] = json!("revision=HEAD");
                        }
                        let request = Parameters(serde_json::from_value(request)?);
                        Box::pin(server.change(request)).await.is_err()
                    };
                    assert!(refused, "the save is never published");
                    TestResult::Ok(())
                };
                tokio::pin!(compared);
                let mut awaited = false;
                loop {
                    tokio::select! {
                        biased;
                        ended = &mut compared => {
                            ended?;
                            break;
                        }
                        () = tokio::time::sleep(Duration::from_millis(5)) => {
                            awaited |= reads.is_comparison_waiting();
                        }
                    }
                }
                assert_eq!(awaited, awaits, "searches: {searches}");
                assert!(!reads.is_comparison_waiting(), "the comparison ended");
            }
        }
        Ok(())
    }

    /// A comparison that names a commit made right before it begins the preparation of that
    /// commit itself, beside the build of the save it waits for. Nothing reports the commit
    /// here, and the save is never built, so no other work can read the commit.
    #[tokio::test]
    async fn a_comparison_prepares_a_commit_no_event_reported() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        super::hermetic_workspace(&root, "[server]\ntimeouts.index = '1s'\n")?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "one function");
        let assembled = unsupervised_server(&root).await?;
        let server = &assembled.server;
        let reads = server.published_reads().await;

        for searches in [false, true] {
            fs::write(
                root.join("lib.rs"),
                format!("pub fn lantern_{searches}() {{}}\n"),
            )?;
            rift_history::fixture::commit_all(&root, "another function");
            fs::write(root.join("lib.rs"), "pub fn saved() {}\n")?;
            let head = rift_history::Repository::open(&root)?
                .resolve("HEAD")?
                .commit_id();
            assert!(!reads.holds_commit(&head));
            let refused = if searches {
                let params: SearchParams = serde_json::from_value(
                    json!({"change": {"from": {"revision": "HEAD"}, "to": {}}}),
                )?;
                let change = params.change.clone().ok_or("a comparison")?;
                let params = (params, super::SearchRows::Page);
                Box::pin(server.change_search(params, change))
                    .await
                    .is_err()
            } else {
                let request = serde_json::from_value(json!({"from": "revision=HEAD"}))?;
                Box::pin(server.change(Parameters(request))).await.is_err()
            };
            assert!(refused, "the save is never published");
            let prepared = async {
                while !reads.holds_commit(&head) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(RECONCILED_READ_MAX, prepared).await?;
        }
        Ok(())
    }

    /// A comparison that does not name the commit under preparation answers beside it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_comparison_without_the_prepared_commit_does_not_wait_for_it() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        super::hermetic_workspace(&root, "")?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "one function");
        let earlier = rift_history::Repository::open(&root)?
            .resolve("HEAD")?
            .commit_id();
        fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
        rift_history::fixture::commit_all(&root, "another function");
        let assembled = unsupervised_server(&root).await?;
        let server = &assembled.server;

        let reads = server.published_reads().await;
        let (begins, begun) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let preparing = std::thread::spawn(move || {
            reads.prepare_commit(&|| {
                let _ = begins.send(());
                // Ends when the test drops its sender.
                let _ = released.lock().map(|released| released.recv());
                true
            })
        });
        begun.recv_timeout(RECONCILED_READ_MAX)?;

        for from in [json!({"cached": true}), json!({"revision": earlier})] {
            let params: SearchParams =
                serde_json::from_value(json!({"change": {"from": from, "to": {}}}))?;
            let change = params.change.clone().ok_or("a comparison")?;
            let params = (params, super::SearchRows::Page);
            let compared = Box::pin(server.change_search(params, change));
            let _ = tokio::time::timeout(RECONCILED_READ_MAX, compared).await??;
        }
        assert!(!preparing.is_finished(), "the preparation is still held");
        drop(release);
        let ended = preparing.join().map_err(|_| "the preparation panicked")?;
        assert!(ended.is_err(), "the preparation was cancelled");
        Ok(())
    }

    #[tokio::test]
    async fn a_successful_rebuild_serves_the_current_declaration() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        fail_rebuild_after_events(directory.path(), server, 3).await?;

        let request = server.validation.take_pending();
        let capture = workspace_capture();
        let outcome = rebuild_workspace(&assembled.context, request, capture).await?;
        assert_eq!(outcome, RebuildOutcome::Published);

        let answer = run_search(server, "lantern").await?;
        assert!(
            !answer.results.is_empty(),
            "the fresh snapshot serves the declaration the failed rebuild missed"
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
    /// startup capture can prove each fixture file old and a later capture reuse its file keys.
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

    async fn server_with_held_context(
        root: &std::path::Path,
    ) -> TestResult<(RiftMcp, std::sync::mpsc::Sender<()>)> {
        held_context_with_library(root, "pub fn beacon() {}\n").await
    }

    async fn held_context_with_library(
        root: &std::path::Path,
        library: &str,
    ) -> TestResult<(RiftMcp, std::sync::mpsc::Sender<()>)> {
        fs::write(root.join("lib.rs"), library)?;
        captured_rust_traversal_metadata(root)?;
        fs::write(
            root.join("rift.toml"),
            concat!(
                "[dependencies]\nresolution='auto'\n[global]\nenabled=false\n",
                "[server]\nlimits.cpu=1\n[server.timeouts]\n",
                "search='1500ms'\nsymbols='1500ms'\nmap='1500ms'\nflows='1500ms'\nedges='1500ms'\n",
            ),
        )?;
        fs::write(
            root.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = 'demo'\nversion = '1.0.0'\nsource = 'registry+https://github.com/rust-lang/crates.io-index'\n",
        )?;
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
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        let (started, running) = tokio::sync::oneshot::channel();
        let started = std::sync::Mutex::new(Some(started));
        let reader = crate::validation::workspace_context_reader();
        assembled.context.context_reader = Arc::new(move |folder, policy, snapshot, cancelled| {
            reader(folder, policy, snapshot, &|| {
                // The child has started. Keep its wait open until the test drops the sender.
                if snapshot
                    .version_command_status()
                    .contains("rustc --version")
                    && let Some(signal) = started
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                {
                    let _ = signal.send(());
                    let _ = held
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recv();
                }
                cancelled()
            })
        });
        crate::validation::prepare_initial_workspace(&assembled.context).await?;
        let server = assembled.supervised().await;
        tokio::time::timeout(UNWAITED_READ_MAX, running).await??;
        Ok((server, release))
    }

    fn assert_demo_is_listed(map: &rmcp::model::ReadResourceResult, revision: &str) -> TestResult {
        let body: serde_json::Value =
            serde_json::from_str(&resource_json_text(map, "rift://map")?)?;
        assert_eq!(body["revision"], revision);
        assert!(
            body["packages"]
                .as_array()
                .is_some_and(|packages| packages.iter().any(|entry| entry["name"] == "demo")),
            "{body}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_package_graphs_wait_for_the_version_command() -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryParams, QueryReadResult};

        let directory = tempfile::tempdir()?;
        let (server, release) = server_with_held_context(directory.path()).await?;
        let ask = |query: &str| {
            server.graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: query.to_owned(),
                ..Default::default()
            })
        };
        for query in ["ASK { ?s a :Symbol }", "SELECT ?s { ?s a :Symbol } LIMIT 1"] {
            let result = tokio::time::timeout(Duration::from_secs(1), ask(query))
                .await
                .map_err(|_| "a symbol read waited for rustc")?
                .map_err(|error| format!("{error:?}"))?
                .0
                .result;
            let QueryReadResult::Results(answer) = result else {
                return Err(format!("{query}: {result:?}").into());
            };
            assert!(
                matches!(&answer.answer, QueryAnswer::Boolean { value: true })
                    || matches!(&answer.answer, QueryAnswer::Bindings { bindings, .. } if bindings.len() == 1)
            );
        }
        let mut packages = Box::pin(ask(
            "SELECT ?value { <rift://namespace/local> :packageNamespace ?value }",
        ));
        tokio::select! {
            result = &mut packages => {
                let result = result.map(|answer| answer.0.result);
                return Err(format!("packages finished during rustc: {result:?}").into());
            }
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
        drop(release);
        let result = packages
            .await
            .map_err(|error| format!("{error:?}"))?
            .0
            .result;
        assert!(matches!(result, QueryReadResult::Results(_)), "{result:?}");
        Ok(())
    }

    #[tokio::test]
    async fn disabled_global_search_returns_beacon_during_a_version_command() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, release) = server_with_held_context(directory.path()).await?;
        let search = || async {
            let params = serde_json::from_value(json!({
                "pattern": "beacon", "target": "symbol", "scope": "all"
            }))?;
            let answer = tokio::time::timeout(
                Duration::from_secs(1),
                server.answered_search(Parameters(params)),
            )
            .await
            .map_err(|_| "a project search waited for rustc")??
            .0;
            assert!(answer.results.iter().any(|hit| matches!(
            &hit.hit, rift_protocol::search::SearchHitTarget::Symbol { symbol } if symbol.name == "beacon"
        )), "{answer:?}");
            TestResult::Ok(())
        };
        search().await?;
        drop(release);
        tokio::time::timeout(UNWAITED_READ_MAX, server.known_dependency_context()).await?;
        search().await
    }

    #[tokio::test]
    async fn map_worker_shares_the_time_spent_waiting_for_packages() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, release) = server_with_held_context(directory.path()).await?;
        let mut map = Box::pin(server.read_map("rift://map", OutputPolicy::All));
        let started = tokio::time::Instant::now();
        tokio::select! {
            result = &mut map => return Err(format!("map finished during rustc: {result:?}").into()),
            () = tokio::time::sleep(Duration::from_millis(900)) => {}
        }
        let _held = server.lanes.hold_tool_workers();
        drop(release);
        let publication = tokio::time::timeout_at(
            started + Duration::from_millis(1500),
            server.known_dependency_context(),
        )
        .await?;
        assert_eq!(
            publication.reads.dependency_context_state(),
            rift_server::DependencyContextState::Known
        );
        let failure = tokio::time::timeout_at(started + Duration::from_secs(2), map)
            .await
            .map_err(|_| "the map worker outlived the map budget")?
            .expect_err("the map worker is held");
        assert!(started.elapsed() >= Duration::from_millis(1500));
        assert!(failure.message.contains("server.timeouts.map"), "{failure}");
        Ok(())
    }

    #[tokio::test]
    async fn map_follows_a_publication_during_a_version_command() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, release) = server_with_held_context(directory.path()).await?;
        let before = current_publication(&server).await;
        let mut map = Box::pin(server.read_map("rift://map", OutputPolicy::All));
        tokio::select! {
            result = &mut map => return Err(format!("map finished during rustc: {result:?}").into()),
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
        fs::write(directory.path().join("README.md"), "# Example\n")?;
        search_symbols(&server, "beacon").await?;
        let after = current_publication(&server).await;
        assert!(!std::ptr::eq(
            before.reads.workspace_index(),
            after.reads.workspace_index()
        ));
        drop(release);
        let result = tokio::time::timeout(Duration::from_millis(1500), map).await??;
        assert_demo_is_listed(&result, after.reads.tree_revision())
    }

    async fn command_deadline<T, E: std::fmt::Display>(
        operation: &str,
        read: impl std::future::Future<Output = Result<T, E>>,
    ) -> TestResult {
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(2), read)
            .await
            .map_err(|_| format!("{operation} exceeded its deadline"))?;
        let elapsed = started.elapsed();
        let Err(failure) = result else {
            return Err(format!("{operation} needs package facts").into());
        };
        assert!(
            (Duration::from_millis(1500)..Duration::from_secs(2)).contains(&elapsed),
            "{operation}: {elapsed:?}"
        );
        let message = failure.to_string();
        assert!(
            message.contains("rustc --version")
                && message.contains(&format!("server.timeouts.{operation}")),
            "{message}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn project_symbols_and_a_typo_do_not_wait_for_rustc() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, release) = server_with_held_context(directory.path()).await?;
        let params = serde_json::from_value(json!({
            "symbol": ["rift://symbol/rust/beacon#beacon", "rift://symbol/rust/beacon#typo"]
        }))?;
        let read = server.symbols(Parameters(params), rmcp::model::Extensions::new());
        let answer = Box::pin(server.timed_request(tokio::time::Instant::now(), "symbols", read))
            .await??
            .0;
        drop(release);
        assert_eq!(answer.symbols[0].sources.len(), 1);
        assert!(
            answer.symbols[1]
                .closest
                .as_ref()
                .is_some_and(|ids| { ids.contains(&answer.symbols[0].symbol) })
        );
        Ok(())
    }

    #[tokio::test]
    async fn project_symbols_keep_calls_outside_the_project_while_discovery_runs() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("tests.rs"),
            "use super::local;\n#[test]\nfn probe() { local(); std::mem::drop(Some(7)); }\n",
        )?;
        let (server, release) = held_context_with_library(
            directory.path(),
            "fn local() {}\n#[cfg(test)]\nmod tests;\n",
        )
        .await?;
        let params = serde_json::from_value(json!({
            "symbol": "rift://symbol/rust/beacon/tests#probe"
        }))?;
        let read = server.symbols(Parameters(params), rmcp::model::Extensions::new());
        let answer = Box::pin(server.timed_request(tokio::time::Instant::now(), "symbols", read))
            .await??
            .0;
        drop(release);
        let calls = answer.symbols[0].sources[0]
            .edges
            .as_ref()
            .and_then(|edges| edges.outgoing.as_ref())
            .ok_or("missing outgoing edges")?;
        assert!(
            calls.items.iter().any(|edge| {
                edge.symbol.as_str().ends_with("#local") && edge.path.as_deref() == Some("lib.rs")
            }),
            "{calls:?}"
        );
        for target in [
            "rift://symbol/rust/core/mem#drop",
            "rift://symbol/rust/core/option#Option/Some",
        ] {
            assert!(
                calls
                    .items
                    .iter()
                    .any(|edge| { edge.symbol.as_str() == target && edge.release.is_none() }),
                "{calls:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn package_reads_and_map_wait_until_the_deadline_for_version_commands() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, release) = server_with_held_context(directory.path()).await?;
        let seed = captured_traversal_seed(&current_publication(&server).await.reads, "beacon")?;
        let walk = || async {
            let params = serde_json::from_value(json!({"scope": "local", "traversal": {
                "seed": seed, "direction": "out", "kinds": ["references"], "depth": 1
            }}))?;
            server
                .search_workspace(&params, server.request_deadline().await)
                .await
                .map_err(rmcp::ErrorData::from)?;
            TestResult::Ok(())
        };
        let flows = || async {
            let address = symbol_request(&seed)?["symbol"].clone();
            let params = serde_json::from_value(json!({"from": address, "to": address}))?;
            server
                .read_flows(params)
                .await
                .map_err(rmcp::ErrorData::from)?;
            TestResult::Ok(())
        };
        let symbols = |address: &str| {
            let params = serde_json::from_value(json!({"fqdn": address}));
            let server = &server;
            async move {
                server
                    .read_symbols(params?)
                    .await
                    .map_err(rmcp::ErrorData::from)?;
                TestResult::Ok(())
            }
        };
        let edges = |direction: &str| {
            let params = serde_json::from_value(json!({"fqdn": seed, "direction": direction}));
            let server = &server;
            async move {
                server
                    .read_edges(params?)
                    .await
                    .map_err(rmcp::ErrorData::from)?;
                TestResult::Ok(())
            }
        };
        symbols(&seed).await?;
        edges("in").await?;
        let now = tokio::time::Instant::now;
        Box::pin(async {
            tokio::try_join!(
                command_deadline("search", server.timed_request(now(), "search", walk())),
                command_deadline("flows", server.timed_request(now(), "flows", flows())),
                command_deadline(
                    "symbols",
                    server.timed_request(
                        now(),
                        "symbols",
                        symbols("rift://symbol/rust/std/vec#Vec")
                    )
                ),
                command_deadline("edges", server.timed_request(now(), "edges", edges("out"))),
                command_deadline("map", server.read_map("rift://map", OutputPolicy::All))
            )
        })
        .await?;
        drop(release);
        let map = server.read_map("rift://map", OutputPolicy::All).await?;
        assert_demo_is_listed(
            &map,
            current_publication(&server).await.reads.tree_revision(),
        )?;
        walk().await?;
        flows().await?;
        Ok(())
    }

    /// The `[global]` table naming the fixture endpoint, then the configured `demo`
    /// release the fixture collection holds.
    fn package_configuration(endpoint: &str) -> String {
        format!(
            "[global]\nenabled = true\nendpoint = \"{endpoint}\"\nattempts = 1\n\
             timeouts.request = \"1s\"\ntimeouts.connect = \"100ms\"\n\n\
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

    #[tokio::test]
    async fn an_inferred_node_module_reports_its_failed_version_command() -> TestResult {
        use rift_dependency::{DependencyContext, StandardLibrary, StandardLibraryAnswer};
        let fixture =
            super::global_api::GlobalFixture::start(super::global_api::SymbolFixture::Valid)
                .await?;
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("index.js"),
            "export function beacon() {}\n",
        )?;
        let server = package_server(
            directory.path(),
            &fixture.endpoint,
            Arc::new(|_, _, _, _| {
                let mut context = DependencyContext::default();
                context.add_standard_libraries(StandardLibraryAnswer {
                    failed_versions: vec![(
                        StandardLibrary::Node,
                        "node --version: toolchain missing".into(),
                    )],
                    ..Default::default()
                });
                Ok(context)
            }),
        )
        .await?;
        let result = server
            .graph_query(rift_protocol::query::QueryParams {
                query: "SELECT ?from { ?from :calls <rift://symbol/javascript/util#promisify> }"
                    .to_owned(),
                ..Default::default()
            })
            .await;
        let Err(failure) = result else {
            return Err("the inferred Node.js runtime needs its version".into());
        };
        let message = rmcp::ErrorData::from(failure).message;
        for detail in ["node --version", "toolchain missing", "Fix the toolchain"] {
            assert!(message.contains(detail), "{message}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn project_calls_answer_while_documentation_selection_is_pending() -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryParams, QueryReadResult};
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(
            root.join("service.py"),
            "def serve(port: int) -> int:\n    return port\n",
        )?;
        fs::write(root.join("main.py"), main_module(1))?;
        captured_python_traversal_metadata(root)?;
        super::hermetic_workspace(root, "")?;
        let assembled = unsupervised_server(root).await?;
        let server = &assembled.server;
        let reads = &server.known_dependency_context().await.reads;
        let caller = captured_traversal_seed(reads, "caller")?;
        let serve = captured_traversal_seed(reads, "serve")?;
        let calls = || {
            server.graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: "SELECT ?caller ?callee { ?caller :calls ?callee }".to_owned(),
                ..Default::default()
            })
        };
        for changed in [false, true] {
            if changed {
                super::hermetic_workspace(root, "[documentation]\nexclude = ['guide.md']\n")?;
            }
            let answer = tokio::time::timeout(Duration::from_secs(2), calls())
                .await
                .map_err(|_| "a local call waited for the documentation collection")?
                .map_err(rmcp::ErrorData::from)?
                .0;
            let QueryReadResult::Results(rows) = answer.result else {
                return Err("expected the local call".into());
            };
            let QueryAnswer::Bindings { bindings, .. } = rows.answer else {
                return Err("expected call bindings".into());
            };
            assert_eq!(bindings.len(), 1);
            let edge = serde_json::to_string(&bindings)?;
            assert!(edge.contains(&caller) && edge.contains(&serve), "{edge}");
        }
        Ok(())
    }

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

        server.known_dependency_context().await;
        let params = serde_json::from_value(json!({"query": "beacon", "scope": "global"}))?;
        let error = server
            .answered_search(Parameters(params))
            .await
            .map(|answer| answer.0)
            .map_err(rmcp::ErrorData::from)
            .expect_err("package search requires the context");
        assert!(
            error.message.contains("the fixture reader fails"),
            "{error:?}"
        );
        let error = server
            .read_map("rift://map", OutputPolicy::All)
            .await
            .expect_err("map requires the context");
        assert!(
            error.message.contains("the fixture reader fails"),
            "{error:?}"
        );
        assert_eq!(
            search_symbols(&server, "local_beacon").await?.results.len(),
            1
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
        let current = server.known_dependency_context().await;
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
            serde_json::from_value(symbol_request(&id)?)?;
        let read = || server.symbols(Parameters(params.clone()), rmcp::model::Extensions::new());
        let first = read().await?.0;
        let [
            rift_protocol::mcp_symbol::SymbolEntry {
                symbol, sources, ..
            },
        ] = first.symbols.as_slice()
        else {
            return Err(format!("one canonical beacon must be found: {first:?}").into());
        };
        assert_eq!(symbol, &params.symbol.as_slice()[0]);
        assert_eq!(sources.len(), 1);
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
    async fn simultaneous_first_reads_share_the_prepared_selection() -> TestResult {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, assembled) = Box::pin(shallow_unsupervised_fixture()).await?;
        let server = &assembled.server;
        let current = server.known_dependency_context().await;
        let offered = current
            .prepared_read_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        let walks = || {
            recorder
                .metrics()
                .find("index.directory_walks", &[])
                .map(|series| series.value().clone())
        };
        let before = walks();
        fs::write(directory.path().join("added.rs"), "pub fn new_name() {}")?;
        // Both readers start before either worker can finish comparing its files.
        let permits = server.lanes.read.operations.available_permits();
        let held = server
            .lanes
            .read
            .operations
            .acquire_many(u32::try_from(permits)?)
            .await?;
        // A cancelled reader must also leave the selection available.
        tokio::select! {
            biased;
            _ = server.capture_tree(&current) => panic!("read ran on a held lane"),
            () = std::future::ready(()) => {}
        }
        let (one, two, ()) = tokio::join!(biased;
            server.capture_tree(&current),
            server.capture_tree(&current),
            async {drop(held);}
        );
        let one = one?.0;
        assert_eq!(one, two?.0);
        assert!(one.get(&CoreProjectPath::new("added.rs")?).is_some());
        if offered {
            assert_eq!(walks(), before);
        }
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
    async fn a_late_creation_keeps_the_supervisor_check_beside_reads() -> TestResult {
        use notify::{Event, EventKind, event::CreateKind};

        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, assembled) = Box::pin(shallow_unsupervised_fixture()).await?;
        let root = directory.path().canonicalize()?;
        let server = &assembled.server;
        let current = Arc::clone(&server.published.read().await.current);
        assert!(server.capture_tree(&current).await?.0.is_current());
        let walks = || {
            recorder
                .metrics()
                .find("index.directory_walks", &[])
                .map(|series| series.value().clone())
        };
        let before = walks();
        let roots = crate::validation::WatchRoots::resolve(&root)?;
        let report = || {
            let event =
                Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("reported"));
            crate::validation::report_watch_outcome(&roots, &server.validation, Ok(event));
        };
        // A report for a folder already gone cannot prove a change. The
        // supervisor has not yet taken the event when these reads run.
        report();
        assert_eq!(server.validation.observed_epoch(), 1);
        assert!(server.capture_tree(&current).await?.0.is_current());
        fs::write(root.join("lib.rs"), "pub fn edited() {}\n")?;
        report();
        let (edited, _) = server.capture_tree(&current).await?;
        assert!(edited.get(&CoreProjectPath::new("lib.rs")?).is_some());
        if reuses_unchanged_paths(server) {
            assert_eq!(walks(), before, "a late creation repeated discovery");
        }
        assert!(
            server
                .validation
                .take_pending()
                .work
                .covers_whole_workspace()
        );

        fs::create_dir(root.join("reported"))?;
        fs::write(root.join("reported/new.rs"), "pub fn added() {}\n")?;
        report();
        let (added, _) = server.capture_tree(&current).await?;
        assert!(
            added
                .get(&CoreProjectPath::new("reported/new.rs")?)
                .is_some()
        );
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

    #[tokio::test]
    async fn a_save_by_renaming_walks_no_other_folder() -> TestResult {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, assembled) = Box::pin(shallow_unsupervised_fixture()).await?;
        let server = &assembled.server;
        assert_eq!(search_symbols(server, "beacon").await?.results.len(), 1);
        if !reuses_unchanged_paths(server) {
            eprintln!("skipped: without a verified status change time every capture walks");
            return Ok(());
        }
        let current = Arc::clone(&server.published.read().await.current);
        let walks = || {
            recorder
                .metrics()
                .find("index.directory_walks", &[])
                .map(|series| series.value().clone())
        };
        let before = walks();
        assert!(before.is_some(), "the first capture walked");

        let staged = directory.path().join(".lib.rs.staged");
        fs::write(&staged, "pub fn lantern() {}\n")?;
        fs::rename(&staged, directory.path().join("lib.rs"))?;
        let source = CoreProjectPath::new("lib.rs")?;
        let (saved, _) = server.capture_tree(&current).await?;
        assert!(saved.get(&source).is_some(), "{saved:?}");
        // The events of the save arrive late, the one of the staged file among them.
        server
            .validation
            .observe_paths([CoreProjectPath::new(".lib.rs.staged")?, source])?;
        let (observed, _) = server.capture_tree(&current).await?;
        assert_eq!(observed, saved);
        assert_eq!(walks(), before);
        Ok(())
    }

    /// A checkout of another worktree is no part of the workspace. Its files are, once the
    /// repository dropped it, and that moves nothing an earlier capture observed.
    #[tokio::test]
    async fn a_save_in_a_checkout_its_repository_dropped_finds_its_files() -> TestResult {
        dropped_checkout_after_save(false).await
    }

    #[tokio::test]
    async fn lost_events_while_a_scan_waits_discover_a_dropped_checkout() -> TestResult {
        dropped_checkout_after_save(true).await
    }

    async fn dropped_checkout_after_save(gaps: bool) -> TestResult {
        let (directory, assembled) = Box::pin(shallow_unsupervised_fixture()).await?;
        let server = &assembled.server;
        let main = tempfile::tempdir()?;
        rift_history::fixture::init(main.path());
        fs::write(main.path().join("other.rs"), "pub fn other() {}\n")?;
        rift_history::fixture::commit_all(main.path(), "introduce other");
        let linked = directory.path().join("linked");
        let folder = linked.to_str().ok_or("the fixture path is UTF-8")?;
        let arguments = ["worktree", "add", "-q", "--detach", folder];
        rift_history::fixture::git(main.path(), &arguments);
        settle_capture_clock(directory.path())?;
        assert_eq!(search_symbols(server, "beacon").await?.results.len(), 1);
        let current = Arc::clone(&server.published.read().await.current);
        let source = CoreProjectPath::new("linked/other.rs")?;
        let roots = crate::validation::WatchRoots::resolve(directory.path())?;
        let report_gap = || {
            let gap =
                notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
            crate::validation::report_watch_outcome(&roots, &server.validation, Ok(gap));
        };
        if gaps {
            report_gap();
        }
        let (before, _) = server.capture_tree(&current).await?;
        assert!(before.get(&source).is_none(), "{before:?}");

        fs::remove_dir_all(main.path().join(".git/worktrees"))?;
        fs::write(linked.join("other.rs"), "pub fn lantern() {}\n")?;
        if gaps {
            let scan = server.validation.observed_epoch();
            let discovery = server.validation.discovery_epoch();
            report_gap();
            assert_eq!(server.validation.observed_epoch(), scan);
            assert_eq!(server.validation.discovery_epoch(), discovery + 1);
        } else {
            server.validation.observe_paths([source.clone()])?;
        }
        let (saved, _) = server.capture_tree(&current).await?;
        assert!(saved.get(&source).is_some(), "{saved:?}");
        Ok(())
    }

    impl RiftMcp {
        pub(crate) fn delay_capture(&self, duration: Duration) {
            let root = self.root.clone();
            self.force_capture_after(duration, move |current| captured_tree(&root, current));
        }
    }

    /// Most one test waits for a request the bounded loop answers on its own.
    const RECONCILED_READ_MAX: std::time::Duration = std::time::Duration::from_secs(60);

    /// The capture a served request runs: every selected file compared with `current`
    /// under its accepted policy, and the configuration file's state.
    fn captured_tree(
        root: &std::path::Path,
        current: &super::PublishedWorkspace,
    ) -> Result<(super::TreeCapture, super::ConfigurationFileState), super::RiftError> {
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
        Ok((captured, super::configuration_file_state(root)))
    }

    /// Runs `read` until `reached` holds, and fails with `waits` when the read answers first.
    ///
    /// The read is woken by whatever it waits for, and `reached` is asked after each step. The
    /// deadline of the request ends a read that never gets there.
    pub(super) async fn waits_after<Answer: std::fmt::Debug>(
        mut read: std::pin::Pin<&mut impl Future<Output = Answer>>,
        reached: impl Fn() -> bool,
        waits: &str,
    ) {
        std::future::poll_fn(|context| match read.as_mut().poll(context) {
            std::task::Poll::Ready(answer) => panic!("{waits}: {answer:?}"),
            std::task::Poll::Pending if reached() => std::task::Poll::Ready(()),
            std::task::Poll::Pending => std::task::Poll::Pending,
        })
        .await;
    }

    /// Change the file during each capture, after the bytes have been read.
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
            keep_writing(&root.join("lib.rs"));
            captured_tree(&root, current)
        });
    }

    /// A `symbols` read waits for the current publication within its deadline.
    #[tokio::test]
    async fn steady_two_successful_saves_keep_the_second_declaration() -> TestResult {
        let (directory, server, id) = canonical_fixture().await?;
        let root = directory.path().to_owned();
        let rounds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&rounds);
        let omitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw = Arc::clone(&omitted);
        let path = CoreProjectPath::new("lib.rs")?;
        server.force_capture(move |current| {
            let n = counted.fetch_add(1, Ordering::SeqCst);
            if current.reads.file_warning(&path).is_some() {
                saw.store(true, Ordering::SeqCst);
            }
            if n < 2 {
                let ty = ["u16", "u32"][n];
                fs::write(
                    root.join("lib.rs"),
                    format!("pub fn beacon() -> {ty} {{ 42 }}\n"),
                )
                .expect("completed save");
            }
            captured_tree(&root, current)
        });
        let params = serde_json::from_value(symbol_request(&id)?)?;
        let answer = server
            .symbols(Parameters(params), rmcp::model::Extensions::new())
            .await?;
        assert!(rounds.load(Ordering::SeqCst) >= 3);
        assert!(
            !omitted.load(Ordering::SeqCst),
            "both reads saw stable bytes"
        );
        assert!(serde_json::to_string(&answer.0)?.contains("u32"));
        Ok(())
    }

    #[tokio::test]
    async fn steady_queued_symbols_name_the_changing_source() -> TestResult {
        use rmcp::handler::server::tool::IntoCallToolResult as _;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        super::hermetic_workspace(root, "")?;
        rift_history::fixture::commit_all(root, "add source");
        let assembled = unsupervised_server(root).await?;
        let server = &assembled.server;
        let id = super::declared_fqdn(&current_publication(server).await.reads, "beacon")?;
        let log = root.join("run.log");
        fs::write(&log, "first\n")?;
        keep_writing(&log);
        fs::write(root.join("lib.rs"), "pub fn beacon() -> u32 { 42 }\n")?;
        let params = serde_json::from_value(symbol_request(&id)?)?;
        let answer = tokio::time::timeout(
            Duration::from_secs(1),
            server.symbols(Parameters(params), rmcp::model::Extensions::new()),
        )
        .await??
        .into_call_tool_result()?;
        let shown = assert_moving_warning(&answer, "run.log");
        assert!(
            shown["symbols"][0]["sources"][0]["preview"]
                .as_str()
                .is_some_and(|text| text.contains("u32"))
        );
        let params =
            serde_json::from_value(json!({"source": shown["symbols"][0]["sources"][0]["source"]}))?;
        let sources =
            tokio::time::timeout(Duration::from_secs(1), server.sources(Parameters(params)))
                .await??;
        assert!(serde_json::to_string(&sources.0)?.contains("42"));
        let params = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": {}}))?;
        let changed =
            tokio::time::timeout(Duration::from_secs(1), server.compared_states(params)).await??;
        assert!(!changed.changes.is_empty());
        let result = rift_protocol::change::ChangeToolResult::from(changed);
        assert_moving_warning(&super::Json(result).into_call_tool_result()?, "run.log");
        Ok(())
    }

    #[tokio::test]
    async fn steady_queued_refusal_names_the_capture_and_reason() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let log = directory.path().join("run.log");
        fs::write(&log, "started\n")?;
        keep_writing(&log);
        let deadline = RequestDeadline::starting(Duration::from_millis(400));
        let Err(error) = server
            .published_workspace(
                rift_protocol::error::ErrorPhase::Read,
                deadline,
                super::StoreRead::Rows,
            )
            .await
        else {
            return Err("unpublished search rows answered".into());
        };
        let detail = error.to_string();
        for part in ["400ms", "run.log", "source.exclude"] {
            assert!(detail.contains(part), "{detail}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn steady_refusal_keeps_the_wait_reason_and_bounds_the_file_list() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        for n in 0..10 {
            let log = directory.path().join(format!("{n}.log"));
            fs::write(&log, "started\n")?;
            keep_writing(&log);
        }
        let current = current_publication(server).await;
        let (tree, configuration) = captured_tree(directory.path(), &current)?;
        server
            .validation
            .ask_for_read(current.epoch, &tree, &configuration, true)?;
        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            workspace_capture(),
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let detail = server
            .readiness_stall(Duration::from_millis(27), None)
            .await;
        for part in ["27ms", "index", "epoch", "source.exclude", "2 more"] {
            assert!(detail.contains(part), "{detail}");
        }
        assert_eq!(detail.matches(".log").count(), 8, "{detail}");
        for n in 0..8 {
            assert!(detail.contains(&format!("{n}.log")), "{detail}");
        }
        Ok(())
    }

    const EDIT_READ_MAX: Duration = Duration::from_millis(1500);

    fn assert_moving_warning<'a>(
        response: &'a rmcp::model::CallToolResponse,
        path: &str,
    ) -> &'a serde_json::Value {
        let rmcp::model::CallToolResponse::Complete(answer) = response else {
            panic!("complete answer")
        };
        let structured = answer
            .structured_content
            .as_ref()
            .expect("structured answer");
        let text = &answer.content[0].as_text().expect("text answer").text;
        for detail in [
            text.as_str(),
            structured["warnings"][0]["detail"]
                .as_str()
                .expect("warning"),
        ] {
            assert!(
                detail.contains(path) && detail.contains("source.exclude"),
                "{detail}"
            );
        }
        structured
    }

    #[tokio::test]
    async fn a_symbols_read_whose_tree_keeps_moving_names_the_omitted_file() -> TestResult {
        use rmcp::handler::server::tool::IntoCallToolResult as _;
        let (directory, server, id) = canonical_fixture().await?;
        capture_a_tree_that_keeps_moving(&server, directory.path());
        let params = serde_json::from_value(symbol_request(&id)?)?;
        let answer = tokio::time::timeout(
            EDIT_READ_MAX,
            server.symbols(Parameters(params), rmcp::model::Extensions::new()),
        )
        .await??
        .into_call_tool_result()?;
        let structured = assert_moving_warning(&answer, "lib.rs");
        assert_eq!(structured["symbols"][0]["sources"], json!([]));

        let mut empty: rift_protocol::mcp_symbol::SymbolsResult =
            serde_json::from_value(structured.clone())?;
        empty.symbols.clear();
        let response = super::Json(empty).into_call_tool_result()?;
        assert_eq!(
            assert_moving_warning(&response, "lib.rs")["symbols"],
            json!([])
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_search_whose_tree_keeps_moving_names_the_omitted_file() -> TestResult {
        let (directory, server) = fixture().await?;
        capture_a_tree_that_keeps_moving(&server, directory.path());
        let answer = tokio::time::timeout(EDIT_READ_MAX, run_search(&server, "beacon")).await??;
        let warnings = serde_json::to_string(&answer.warnings)?;
        assert!(
            warnings.contains("lib.rs") && warnings.contains("source.exclude"),
            "{warnings}"
        );
        Ok(())
    }

    /// The next capture always meets another write, even on a fast filesystem.
    fn keep_writing(path: &std::path::Path) -> Arc<std::sync::Mutex<bool>> {
        let writing = Arc::new(std::sync::Mutex::new(true));
        write_again(path, Arc::clone(&writing), rift_index::on_capture_read);
        write_again(path, Arc::clone(&writing), rift_index::on_catalog_read);
        writing
    }

    fn write_again(
        path: &std::path::Path,
        writing: Arc<std::sync::Mutex<bool>>,
        install: fn(&std::path::Path, rift_index::ReadHook),
    ) {
        let written = path.to_owned();
        install(
            path,
            Box::new(move || {
                use std::io::Write as _;
                let running = writing.lock().expect("writer");
                if !*running {
                    return;
                }
                fs::OpenOptions::new()
                    .append(true)
                    .open(&written)
                    .expect("log")
                    .write_all(b"next\n")
                    .expect("append");
                write_again(&written, Arc::clone(&writing), install);
            }),
        );
    }

    #[tokio::test]
    async fn a_steady_writer_leaves_symbols_sources_and_change_available() -> TestResult {
        use rmcp::handler::server::tool::IntoCallToolResult as _;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        super::hermetic_workspace(root, "")?;
        rift_history::fixture::commit_all(root, "add source");
        let server = RiftMcp::build_settled(root, WorkspaceIndexLimits::default()).await?;
        let id = super::declared_fqdn(&current_publication(&server).await.reads, "beacon")?;
        let log = root.join("run.log");
        fs::write(&log, "started\n")?;
        let writing = keep_writing(&log);
        let saved = "pub fn beacon() -> u32 { 42 }\n";
        fs::write(root.join("lib.rs"), saved)?;
        let params = serde_json::from_value(symbol_request(&id)?)?;
        let answer = tokio::time::timeout(
            EDIT_READ_MAX,
            server.symbols(Parameters(params), rmcp::model::Extensions::new()),
        )
        .await??
        .into_call_tool_result()?;
        let structured = assert_moving_warning(&answer, "run.log");
        let source = &structured["symbols"][0]["sources"][0];
        assert!(
            source["preview"]
                .as_str()
                .is_some_and(|text| text.contains("u32")),
            "{source}"
        );
        let params = serde_json::from_value(json!({"source": source["source"]}))?;
        let sources =
            tokio::time::timeout(EDIT_READ_MAX, server.sources(Parameters(params))).await??;
        assert!(serde_json::to_string(&sources.0)?.contains("42"));
        let params = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": {}}))?;
        let changed = tokio::time::timeout(EDIT_READ_MAX, server.compared_states(params)).await??;
        assert!(!changed.changes.is_empty());
        let result = rift_protocol::change::ChangeToolResult::from(changed);
        assert_moving_warning(&super::Json(result).into_call_tool_result()?, "run.log");
        let path = CoreProjectPath::new("run.log")?;
        tokio::time::timeout(EDIT_READ_MAX, async {
            loop {
                let changed = server.validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if current_publication(&server)
                    .await
                    .reads
                    .file_warning(&path)
                    .is_some()
                {
                    break;
                }
                changed.await;
            }
        })
        .await
        .map_err(|_| "the omission did not publish")?;
        *writing.lock().expect("writer") = false;
        let last = fs::read_to_string(&log)?;
        tokio::time::timeout(EDIT_READ_MAX, async {
            loop {
                let changed = server.validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let current = current_publication(&server).await;
                if current.reads.file_warning(&path).is_none() {
                    let file = current
                        .reads
                        .workspace_index()
                        .text_file(&path)
                        .expect("resting log");
                    assert_eq!(file.content(), last);
                    break;
                }
                changed.await;
            }
        })
        .await
        .map_err(|_| "the last write did not publish")?;
        Ok(())
    }

    /// An epoch that moves while every file key stays equal is an observation that changed
    /// no byte: the capture finds no file moved, so the read answers
    /// from it with nothing to warn about.
    #[tokio::test]
    async fn a_read_whose_epoch_moves_with_every_file_key_equal_answers() -> TestResult {
        let (_directory, server) = fixture().await?;
        let validation = Arc::clone(&server.validation);
        let unit = CoreProjectPath::new("lib.rs")?;
        server.force_capture(move |current| {
            // What a write that lands the bytes a file already held leaves behind.
            validation.observe_paths([unit.clone()])?;
            Ok((
                rift_index::TreeCapture::default(),
                current.configuration.file_state.clone(),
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
            answer.warnings.is_empty(),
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

    /// Fails as a capture does whose file `lib.rs` moved while it was read.
    fn moving_files<Answer>() -> Result<Answer, super::RiftError> {
        errors::index::workspace_changed_during_capture()
            .path("lib.rs")
            .fail()
    }

    /// Files that move under more captures than one attempt makes hold a read back. It
    /// answers once they are quiet and asks for no rebuild.
    #[tokio::test]
    async fn a_read_waits_while_files_move_under_its_captures() -> TestResult {
        const MOVING_CAPTURES: usize = 2 * super::INDEX_CAPTURE_ATTEMPTS_MAX + 1;
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        server.known_dependency_context().await;
        let root = fs::canonicalize(directory.path())?;
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&captures);
        let observed = server.validation.observed_epoch();
        server.force_capture(move |current| {
            if counted.fetch_add(1, Ordering::SeqCst) < MOVING_CAPTURES {
                return moving_files();
            }
            captured_tree(&root, current)
        });
        let answer = tokio::time::timeout(RECONCILED_READ_MAX, run_search(server, "beacon"));
        assert!(!answer.await??.results.is_empty());
        assert!(captures.load(Ordering::SeqCst) > MOVING_CAPTURES);
        assert_eq!(
            server.validation.observed_epoch(),
            observed,
            "the read asks for no rebuild"
        );
        Ok(())
    }

    /// A file that moves after the publication a comparison reads costs another comparison, not
    /// the answer.
    #[tokio::test]
    async fn a_comparison_is_repeated_while_its_files_move() -> TestResult {
        const MOVING_COMPARISONS: usize = super::INDEX_CAPTURE_ATTEMPTS_MAX - 1;
        let (_directory, server) = fixture().await?;
        let comparisons = std::sync::atomic::AtomicUsize::new(0);
        let compare = || async {
            if comparisons.fetch_add(1, Ordering::SeqCst) < MOVING_COMPARISONS {
                return moving_files().map_err(|error| {
                    error
                        .mcp()
                        .tool_failure(rift_protocol::error::ErrorPhase::Read)
                });
            }
            Ok("compared")
        };
        let answer = server.over_resting_files(compare).await;
        assert_eq!(
            answer.map_err(|failure| format!("{failure:?}"))?,
            "compared"
        );
        assert_eq!(comparisons.load(Ordering::SeqCst), MOVING_COMPARISONS + 1);
        Ok(())
    }

    /// Files that never rest end a comparison after its last attempt, with the reason.
    #[tokio::test]
    async fn a_comparison_of_files_that_never_rest_is_refused() -> TestResult {
        let (_directory, server) = fixture().await?;
        let comparisons = std::sync::atomic::AtomicUsize::new(0);
        let compare = || async {
            comparisons.fetch_add(1, Ordering::SeqCst);
            moving_files::<()>().map_err(|error| {
                error
                    .mcp()
                    .tool_failure(rift_protocol::error::ErrorPhase::Read)
            })
        };
        let refused = server.over_resting_files(compare).await;
        let refusal = refused.expect_err("the files never rest");
        let attempts = comparisons.load(Ordering::SeqCst);
        assert_eq!(attempts, super::INDEX_CAPTURE_ATTEMPTS_MAX);
        let refusal = format!("{refusal:?}");
        assert!(
            refusal.contains("lib.rs") && refusal.contains("source.exclude"),
            "{refusal}"
        );
        Ok(())
    }

    /// Files that never come to rest end a read at its own deadline, with the progress of the
    /// index, and not before.
    #[tokio::test]
    async fn a_read_over_files_that_never_rest_ends_at_its_deadline() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        super::hermetic_workspace(&root, "[server]\ntimeouts.index = '1s'\n")?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let assembled = unsupervised_server(&root).await?;
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&captures);
        assembled.server.force_capture(move |_current| {
            counted.fetch_add(1, Ordering::SeqCst);
            moving_files()
        });
        let refusal = run_search(&assembled.server, "beacon")
            .await
            .expect_err("no capture succeeds");
        assert!(captures.load(Ordering::SeqCst) > super::INDEX_CAPTURE_ATTEMPTS_MAX);
        assert!(refusal.message.contains("1000ms"), "{refusal:?}");
        assert!(
            refusal.message.contains("lib.rs") && refusal.message.contains("source.exclude"),
            "{refusal:?}"
        );
        Ok(())
    }

    /// The comparison after a query finds files that move: the tree is another one by then,
    /// and the query starts over instead of failing.
    #[tokio::test]
    async fn a_tree_that_moves_under_its_comparison_does_not_match() -> TestResult {
        let (_directory, server) = fixture().await?;
        let current = Arc::clone(&server.published.read().await.current);
        assert!(server.tree_matches(&resolved_tree(&current)).await?);
        server.force_capture(|_current| moving_files());
        assert!(!server.tree_matches(&resolved_tree(&current)).await?);
        Ok(())
    }

    /// A Git command that still writes files leaves a read waiting: it answers from the files
    /// of one state, once the command removed its index lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_read_waits_for_the_end_of_a_git_command_that_writes_files() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        let configuration = "[server]\ntimeouts.git = '30s'\ntimeouts.index = '60s'\n";
        super::hermetic_workspace(&root, configuration)?;
        let write = |file: &str, branch: &str| {
            let text = format!("pub fn branch_{branch}_{file}() {{}}\n");
            fs::write(root.join(format!("{file}.rs")), text)
        };
        for file in ["one", "two", "three"] {
            write(file, "old")?;
        }
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "the old branch");
        let assembled = unsupervised_server(&root).await?;
        let UnsupervisedServer {
            server,
            context,
            _invalidations: invalidations,
        } = assembled;
        let validation = Arc::clone(&context.validation);
        let watcher = unwatched(&root, &validation)?;
        let supervisor = tokio::spawn(crate::validation::run_index_supervisor_with(
            watcher,
            invalidations,
            context,
            build_workspace_candidate,
        ));
        assert!(!run_search(&server, "branch_old").await?.results.is_empty());

        let lock = root.join(".git/index.lock");
        fs::write(&lock, "")?;
        write("one", "new")?;
        write("two", "new")?;
        let named = [
            CoreProjectPath::new("one.rs")?,
            CoreProjectPath::new("two.rs")?,
        ];
        let named = validation.observe_paths(named)?;
        // The index takes the first files while the command goes on.
        let rebuilt = async {
            while server.published.read().await.current.epoch < named {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(RECONCILED_READ_MAX, rebuilt).await?;
        let read = run_search(&server, "branch");
        tokio::pin!(read);
        let (recorder, drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_mcp=debug")
            .install()?;
        let drain = std::cell::RefCell::new(drain);
        let is_waiting = || {
            let records = drain.borrow_mut().queued_records();
            let mut messages = records.iter().map(|record| record.message().to_owned());
            messages.any(|message| message == "a read waits for the files a Git command writes")
        };
        waits_after(read.as_mut(), is_waiting, "the command still writes").await;
        drop(recorder);

        write("three", "new")?;
        validation.observe_paths([CoreProjectPath::new("three.rs")?])?;
        fs::remove_file(&lock)?;
        validation.observe_git_control()?;
        let answer = tokio::time::timeout(RECONCILED_READ_MAX, read).await??;
        let answer = serde_json::to_string(&answer.results)?;
        for file in ["one", "two", "three"] {
            assert!(answer.contains(&format!("branch_new_{file}")), "{answer}");
            assert!(!answer.contains(&format!("branch_old_{file}")), "{answer}");
        }
        validation.cancellation.cancel();
        supervisor.await?;
        Ok(())
    }

    /// A read whose time ends while a Git command writes is refused with that reason: an
    /// answer could hold files of two states.
    #[tokio::test]
    async fn a_read_is_refused_while_a_git_command_writes_past_its_deadline() -> TestResult {
        use crate::validation::GitWrites;

        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        super::hermetic_workspace(&root, "[server]\ntimeouts.index = '1s'\n")?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let assembled = unsupervised_server(&root).await?;
        let server = &assembled.server;
        server.validation.note_git_writes(GitWrites::Checkout);
        let refusal = run_search(server, "beacon")
            .await
            .expect_err("the command goes on");
        assert!(
            refusal.message.contains("a Git command still writes"),
            "{refusal:?}"
        );
        server.validation.note_git_writes(GitWrites::Over);
        assert!(!run_search(server, "beacon").await?.results.is_empty());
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
        // A read left waiting between two steps can hold a place in the queue of the
        // publication, so nothing but the test may write it from here.
        server.known_dependency_context().await;
        let mut waiting = Box::pin(search_symbols(server, &latest));
        waits_after(
            waiting.as_mut(),
            || captures.load(Ordering::Relaxed) >= 1,
            &format!(
                "a publication left behind epoch {superseded}, before the read began, must \
                 not answer the read"
            ),
        )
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
            fresh.warnings.is_empty(),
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

        // A read left waiting between two steps can hold a place in the queue of the
        // publication, so nothing but the test may write it from here.
        server.known_dependency_context().await;
        let mut waiting = Box::pin(search_symbols(server, "lantern"));
        waits_after(
            waiting.as_mut(),
            || captures.load(Ordering::Relaxed) >= 1,
            "the read waits for the rebuild it asked for",
        )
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

        waits_after(
            waiting.as_mut(),
            || captures.load(Ordering::Relaxed) >= 2,
            "a supersession that moved nothing must not answer the read",
        )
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
            fresh.warnings.is_empty(),
            "the read answers from a current publication: {:?}",
            fresh.warnings
        );
        Ok(())
    }

    /// A capture stopped while it runs by an observation of what the read already
    /// captured proves no movement, exactly as one superseded at publication does: the
    /// read captures again, finds its previous tree, and keeps waiting for its rebuild.
    #[tokio::test]
    async fn a_capture_stopped_by_a_late_report_leaves_the_read_waiting() -> TestResult {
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

        // A read left waiting between two steps can hold a place in the queue of the
        // publication, so nothing but the test may write it from here.
        server.known_dependency_context().await;
        let mut waiting = Box::pin(search_symbols(server, "lantern"));
        waits_after(
            waiting.as_mut(),
            || captures.load(Ordering::Relaxed) >= 1,
            "the read waits for the rebuild it asked for",
        )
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

        waits_after(
            waiting.as_mut(),
            || captures.load(Ordering::Relaxed) >= 2,
            "a stopped capture that moved nothing must not answer the read",
        )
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
            fresh.warnings.is_empty(),
            "the read answers from a current publication: {:?}",
            fresh.warnings
        );
        Ok(())
    }

    #[tokio::test]
    async fn code_reads_answer_while_documentation_selection_is_pending() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let root = directory.path();
        let server = &assembled.server;
        let before = server.known_dependency_context().await;
        assert_eq!(search_symbols(server, "beacon").await?.results.len(), 1);
        super::hermetic_workspace(root, "[documentation]\nexclude = ['guide.md']\n")?;
        let answer =
            tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(server, "beacon")).await??;
        assert_eq!(answer.results.len(), 1);
        let params = serde_json::from_value(json!({"query": "beacon", "target": "symbol"}))?;
        assert_eq!(
            server
                .answered_search(Parameters(params))
                .await?
                .0
                .results
                .len(),
            1
        );
        assert!(server.validation.observed_epoch() > before.epoch);
        assert_eq!(current_publication(server).await.epoch, before.epoch);

        let docs = serde_json::from_value(json!({"query": "beacon", "target": "documentation"}))?;
        let mut waiting = Box::pin(server.answered_search(Parameters(docs)));
        tokio::select! {
            _ = &mut waiting => panic!("documentation read must wait"),
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            workspace_capture(),
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        waiting.await?;
        let after = current_publication(server).await;
        assert_eq!(
            after
                .reads
                .workspace_index()
                .sources_shared_with(before.reads.workspace_index()),
            1
        );
        assert!(Arc::ptr_eq(
            before.reads.dependency_context(),
            after.reads.dependency_context()
        ));

        super::hermetic_workspace(root, "[documentation]\nenabled = false\n")?;
        fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
        let mut changed = Box::pin(search_symbols(server, "lantern"));
        waits_after(
            changed.as_mut(),
            || server.validation.observed_epoch() > after.epoch,
            "a source edit must wait for current code",
        )
        .await;
        let outcome = rebuild_workspace(
            &assembled.context,
            server.validation.take_pending(),
            workspace_capture(),
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        assert_eq!(changed.await?.results.len(), 1);
        Ok(())
    }

    /// A stalled source rebuild spends the read deadline and reports index progress.
    #[tokio::test]
    async fn a_read_of_a_pending_edit_fails_with_progress() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "[server]\ntimeouts.index = \"1s\"\n")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        fs::write(directory.path().join("lib.rs"), "pub fn lantern() {}\n")?;
        let epoch = observe_without_recording_a_failure(server, "lib.rs", 3)?;
        assert_eq!(epoch, 3);
        assert_eq!(server.published.read().await.current.epoch, 0);
        let error = tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(server, "beacon"))
            .await
            .map_err(|_| "a pending edit must exhaust the readiness deadline")?
            .expect_err("a pending edit cannot answer from the old publication");
        let progress = server
            .index_status()
            .await
            .progress_text(|count| count.to_string());
        assert!(error.message.contains(&progress), "{error:?}");
        assert_eq!(
            error.data.ok_or("typed readiness failure")?["code"],
            json!("temporarily_unavailable")
        );
        Ok(())
    }

    /// A captured configuration change still needs acceptance before a read can use its
    /// policy. Without a publisher, the existing readiness deadline refuses the read.
    #[tokio::test]
    async fn a_read_waits_for_configuration_acceptance_before_answering() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "[server]\ntimeouts.index = \"1s\"\n")?;
        let assembled = unsupervised_server(directory.path()).await?;
        let server = &assembled.server;
        fs::write(directory.path().join("lib.rs"), "pub fn lantern0() {}\n")?;
        server
            .validation
            .observe_paths([CoreProjectPath::new("lib.rs")?])?;
        publish_behind(&assembled, "pub fn lantern1() {}\n".to_owned()).await?;
        super::hermetic_workspace(directory.path(), "[server]\ntimeouts.index = \"0ms\"\n")?;

        let error = tokio::time::timeout(UNWAITED_READ_MAX, search_symbols(server, "beacon"))
            .await
            .map_err(|_| "configuration acceptance must stay inside the readiness bound")?
            .expect_err("an unpublished configuration must not answer from the old policy");

        assert!(
            error.message.contains("index") && error.message.contains("1000ms"),
            "{error:?}"
        );
        let wire = error.data.ok_or("typed refusal")?;
        assert_eq!(wire["code"], json!("temporarily_unavailable"));
        assert_eq!(wire["phase"], json!("read"));
        Ok(())
    }

    /// Refuse a configuration that changes on the last capture.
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
                super::hermetic_workspace(&root, "[server]\ntimeouts.index = \"0ms\"\n")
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
            move |index, collection, cancellation, analyzer_revision| {
                gate.attach(index);
                LexicalLane::spawn_over(
                    gate,
                    crate::validation::lexical_double::UNBOUNDED,
                    collection,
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
    /// `search.timeouts.database` for it, with its lexical lane held at the gate so no write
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
            "\n[search]\npool_slots = 1\ntimeouts.database = \"100ms\"\n",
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
            move |index, collection, cancellation, analyzer_revision| {
                gate.attach(index);
                LexicalLane::spawn_over(
                    gate,
                    crate::validation::lexical_double::UNBOUNDED,
                    collection,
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

    /// A read that cannot acquire the store within its deadline reports indexing progress;
    /// the next read uses the store after the connection is released.
    #[tokio::test]
    async fn a_search_with_no_pooled_connection_fails_at_its_read_deadline() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double, database) = server_over_one_slot(directory.path()).await?;
        double.release_one();
        search_after_population(&server, "beacon").await?;
        let held = database.hold_connection().await?;
        let params = serde_json::from_value(json!({"query": "beacon"}))?;
        let failure = super::LIST_DEADLINE
            .scope(
                RequestDeadline::starting(Duration::from_millis(100)),
                server.answered_search(Parameters(params)),
            )
            .await
            .err()
            .ok_or("the held connection outlasts the read deadline")?;
        let super::ToolFailure::Registered(failure, _) = failure else {
            return Err("a store deadline returns a registered failure".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        assert!(failure.to_string().contains("indexing"), "{failure:?}");
        drop(held);
        let answer = run_search(&server, "beacon").await?;
        assert!(!answer.results.is_empty());
        assert!(answer.warnings.is_empty());
        Ok(())
    }

    /// A pattern read waits for a pooled connection and answers from the published rows.
    #[tokio::test]
    async fn a_pattern_search_waits_for_its_pooled_connection() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double, database) = server_over_one_slot(directory.path()).await?;
        double.release_one();
        search_after_population(&server, "beacon").await?;
        let params = serde_json::from_value(json!({"pattern": r"fn bea\w+\(", "target": "file"}))?;
        let held = database.hold_connection().await?;
        let mut read = Box::pin(server.answered_search(Parameters(params)));
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(read.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        tokio::select! {
            _answer = &mut read => return Err("the held connection must keep the read waiting".into()),
            () = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
        drop(held);
        let answer = read.await?.0;
        assert_eq!(
            pattern_hits(&answer),
            vec![(Some("lib.rs".to_owned()), Some((4, 14)))]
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
        assert!(answer.warnings.is_empty());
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
        // The watcher starts after the initial build, and only a read sees an edit before
        // it runs, so the edit repeats until the watcher reports one.
        let edit = |attempt: usize| {
            fs::write(
                root.join("lib.rs"),
                format!("pub fn beacon() {{}}\npub fn lantern_{attempt}() {{}}\n"),
            )
        };
        edit(0)?;
        let mut newer = current_publication(&server).await;
        for attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            if newer.reads.tree_revision() != stale.reads.tree_revision()
                && newer.preparation.is_none()
            {
                break;
            }
            edit(attempt + 1)?;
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
        // The watcher starts after the initial build, and only a read sees an edit before
        // it runs, so the edit repeats until the watcher reports one.
        let edit = |attempt: usize| {
            fs::write(
                root.join("README.md"),
                format!("# Example\n\nCalls `beacon`.\n\nEdit {attempt}.\n"),
            )
        };
        edit(0)?;
        let mut newer = current_publication(&server).await;
        for attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            if pages_of(&newer) != pages_of(&stale) && newer.preparation.is_none() {
                break;
            }
            edit(attempt + 1)?;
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

    /// While a served sync waits for its lexical write, a whole build of another worktree
    /// and a rebuild of the synced one take their turns.
    #[tokio::test(start_paused = true)]
    async fn a_served_sync_waiting_for_its_write_leaves_the_lane() -> TestResult {
        use crate::collection_gate::CollectionPriority;
        use crate::index_management::{IndexProgress, SyncMode};

        const STEP_MAX: Duration = Duration::from_secs(10);
        let directory = tempfile::tempdir()?;
        // The store holds the first write, so the sync's own waits behind it.
        let (server, _double) = server_over_gated_store(directory.path(), "").await?;
        let gate = server.collection_gate().clone();
        let ticket = server.sync_ticket();
        let (handed, mut written) = tokio::sync::watch::channel(false);
        // The sync reports its pages once it handed its write.
        let progress = |step: IndexProgress| {
            if matches!(step, IndexProgress::DocumentationWritten { .. }) {
                handed.send_replace(true);
            }
        };
        let sync = Box::pin(server.sync_served((SyncMode::Initial, Some(1)), &ticket, &progress));
        let builds = async {
            tokio::time::timeout(STEP_MAX, written.wait_for(|handed| *handed)).await??;
            let cancellation = tokio_util::sync::CancellationToken::new();
            let other = gate.build(
                std::path::Path::new("/work/agent-a"),
                CollectionPriority::Asked,
            );
            let batch = tokio::time::timeout(STEP_MAX, other.turn(&cancellation))
                .await?
                .ok_or("a build of another worktree takes its turn")?;
            let rebuild = gate.turn(&server.root, CollectionPriority::Asked, &cancellation);
            let rebuild = tokio::time::timeout(STEP_MAX, rebuild)
                .await?
                .ok_or("a rebuild of the synced worktree takes its turn")?;
            drop((batch, rebuild));
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        tokio::select! {
            ended = sync => Err(format!("the held sync ended: {:?}", ended.map(|_| ())).into()),
            built = builds => built,
        }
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

    fn resolved_tree(published: &Arc<PublishedWorkspace>) -> super::ResolvedWorkspace {
        super::ResolvedWorkspace::current(Arc::clone(published), Duration::ZERO)
    }

    /// The publication `server` currently answers from.
    async fn current_publication(server: &RiftMcp) -> Arc<PublishedWorkspace> {
        Arc::clone(&server.published.read().await.current)
    }

    /// A pattern read answers from the held text while the first write is held, and reads the
    /// candidates of the captured tree once it landed.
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

        let answer = server.answered_search(Parameters(params.clone())).await?.0;
        assert_eq!(located(&answer), expected);
        assert!(server.lexical.whole_unwritten(), "the first write is held");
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

    /// While the first write of the whole tree is held, a pattern answers for the files as
    /// they are now, an edited, a new and a removed one included, as a search of its own and
    /// inside a query. Ranked text waits for the rows. Once they are stored, the pattern
    /// gives the same answer from them.
    #[tokio::test(start_paused = true)]
    async fn a_pattern_answers_an_edit_while_the_whole_tree_is_written() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("gone.rs"), "pub fn harbor() {}\n")?;
        let (server, double) = server_over_gated_store(root, "").await?;
        let params: SearchParams =
            serde_json::from_value(json!({"pattern": r"fn \w+\(", "target": "file"}))?;
        let before = server.answered_search(Parameters(params.clone())).await?.0;
        assert_eq!(answered_paths(&before), ["gone.rs", "lib.rs"]);

        fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
        fs::write(root.join("new.rs"), "\npub fn relay() {}\n")?;
        fs::remove_file(root.join("gone.rs"))?;
        let held = server.answered_search(Parameters(params.clone())).await?.0;
        assert_eq!(
            pattern_hits(&held),
            vec![
                (Some("lib.rs".to_owned()), Some((4, 15))),
                (Some("new.rs".to_owned()), Some((5, 14))),
            ]
        );
        let inside = serde_json::from_value(json!({
            "query": "SELECT ?path { SERVICE :search { \
                      ?hit :pattern 'fn relay'; :target 'file'; :path ?path } }"
        }))?;
        let inside = server.search_query(Parameters(inside)).await?.0;
        let inside = serde_json::to_value(inside.result)?.to_string();
        assert!(inside.contains("new.rs"), "{inside}");
        assert!(server.lexical.whole_unwritten(), "the first write is held");

        let mut text = Box::pin(run_search(&server, "lantern"));
        tokio::select! {
            _ = &mut text => return Err("ranked text answered before its rows".into()),
            () = tokio::time::sleep(Duration::from_millis(100)) => {},
        }
        // The first write, then the edits, in as many writes as there were publications.
        for _write in 0..=SEARCH_TIER_ATTEMPTS_MAX {
            double.release_one();
        }
        assert!(!text.await?.results.is_empty());
        let candidates = trigram_candidates_after_population(&server, &params).await?;
        assert_eq!(candidates.candidates().len(), 2, "lib.rs and new.rs");
        let stored = server.answered_search(Parameters(params)).await?.0;
        assert_eq!(stored.results, held.results);
        assert_eq!(stored.pagination, held.pagination);
        Ok(())
    }

    /// The patterns [`stored_rows_answer_as_the_held_text`] compares: a literal, one
    /// ignoring case, an alternation, a line's end, one crossing a line, and one no file
    /// matches.
    const COMPARED_PATTERNS: [&str; 6] = [
        "harbor",
        r"(?i)HARBOR \w+",
        "beacon|relay",
        r"harbor \w+$",
        r"harbor \w+\n",
        "harbor absent",
    ];

    /// Checks that each compared pattern gives the same answer over the rows `server` stored
    /// for its tree and over the text the publication holds, and returns the paths of the
    /// files holding `harbor`.
    async fn stored_rows_answer_as_the_held_text(server: &RiftMcp) -> TestResult<Vec<String>> {
        let published = current_publication(server).await;
        let mut paths = Vec::new();
        for pattern in COMPARED_PATTERNS {
            for target in ["file", "symbol", "all"] {
                for (page, max_results) in [(1, 100), (1, 2), (2, 2)] {
                    let params: SearchParams = serde_json::from_value(json!({
                        "pattern": pattern, "target": target, "page": page,
                        "max_results": max_results, "include": {"source": true},
                    }))?;
                    let ranking = server
                        .ranking(&params, &published)
                        .await?
                        .ok_or("the store holds the served tree")?;
                    assert!(
                        ranking.answer.pattern_candidates().is_some(),
                        "the stored rows select the files of {pattern}"
                    );
                    let stored = published.reads.search(&params, &ranking.answer)?;
                    let held = published
                        .reads
                        .search(&params, &StoreAnswer::identifier_only())?;
                    assert_eq!(stored, held, "{pattern}, {target}, page {page}");
                    if pattern == "harbor" && target == "file" && max_results == 100 {
                        paths = answered_paths(&held)
                            .into_iter()
                            .map(str::to_owned)
                            .collect();
                        paths.dedup();
                    }
                }
            }
        }
        Ok(paths)
    }

    /// A pattern search that began in time runs to its end: the budget of its waits does not
    /// cut the search itself short.
    #[tokio::test]
    async fn a_pattern_search_outlasts_the_budget_of_its_waits() -> TestResult {
        let (_directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let resolved =
            super::ResolvedWorkspace::current(current_publication(server).await, Duration::ZERO);
        let deadline = RequestDeadline::starting(Duration::ZERO);
        assert!(deadline.is_spent());
        let params = serde_json::from_value(json!({"pattern": r"b.*n\(\)", "target": "file"}))?;

        let (answer, _) = Box::pin(server.route_current_tree_search(
            resolved,
            (params, super::SearchRows::Page),
            StoreAnswer::identifier_only(),
            Vec::new(),
            super::EngineReferences::default(),
            deadline,
        ))
        .await?;

        assert_eq!(answered_paths(&answer.0), ["lib.rs"]);
        Ok(())
    }

    /// Waits until `lane` has `free` permits.
    async fn permits_free(lane: &crate::blocking::ReadLane, free: usize) -> TestResult {
        let reached = async {
            while lane.operations.available_permits() != free {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        Ok(tokio::time::timeout(Duration::from_secs(10), reached).await?)
    }

    /// A search another Rift server asked for ends with the request of that server. Here the
    /// search holds the one read permit when its request ends: it stops before the first file
    /// and gives the permit back.
    #[tokio::test]
    async fn an_internal_search_ends_with_its_request_and_frees_its_permit() -> TestResult {
        let (directory, mut assembled) = unsupervised_fixture().await?;
        // A pending startup write could otherwise wake a cancelled search.
        assembled.server.search_index_ready().await?;
        assembled.server.lanes = super::WorkerLanes::isolated(1);
        let root = directory.path().to_path_buf();
        assembled
            .server
            .force_capture(move |current| captured_tree(&root, current));
        let server = assembled.server.clone();
        let lane = server.lanes.read.clone();
        // The lane's one thread is busy, so an admitted search holds its permit and waits.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (occupied, ready) = tokio::sync::oneshot::channel();
        let ended = super::CancellationToken::new();
        lane.run_on_blocking_thread("held thread", ended, move |_, pool| {
            pool.spawn(move || {
                let _ = occupied.send(());
                let _ = held.recv();
            });
            Ok(())
        })
        .await?;
        ready.await?;
        permits_free(&lane, 1).await?;

        let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
        let (serving, client) = tokio::join!(
            server.clone().serve(server_transport),
            ().serve(client_transport)
        );
        let (serving, client) = (serving?, client?);
        let request = CallToolRequestParams::new("search_retrieval")
            .with_arguments(arguments(&json!({"pattern": "b.*n", "target": "file"}))?);
        let context = super::RequestContext::new(
            rmcp::model::NumberOrString::Number(1),
            serving.peer().clone(),
        );
        let ended = context.ct.clone();
        let call = tokio::spawn(async move {
            Box::pin(super::ServerHandler::call_tool(&server, request, context)).await
        });
        permits_free(&lane, 0).await?;
        ended.cancel();
        release.send(())?;

        let answer = tokio::time::timeout(Duration::from_secs(10), call).await???;
        let rmcp::model::CallToolResponse::Complete(answer) = answer else {
            return Err("a search completes".into());
        };
        let (_, identity) =
            crate::output::completed_failure(&answer).ok_or("the ended search answers nothing")?;
        assert_eq!(identity, errors::server::read_cancelled::SLUG.as_str());
        permits_free(&lane, 1).await?;
        client.cancel().await?;
        serving.cancel().await?;
        Ok(())
    }

    /// The stored rows of a repository and the text in memory answer a pattern alike, over a
    /// parsed file, a file split into chunks, one spanning syntax parts, one held as text
    /// alone and one that is no text, and again after an edit, a new and a removed file.
    #[tokio::test]
    async fn a_pattern_answers_alike_from_memory_and_from_the_stored_rows() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        large_file_workspace(&root, "")?;
        fs::write(root.join("notes.txt"), "a harbor note\nharbor end\n")?;
        fs::write(root.join("gone.txt"), "harbor gone\n")?;
        fs::write(root.join("raw.txt"), b"harbor \xff\xfe\0 raw\n")?;
        rift_history::fixture::commit_all(&root, "seed");
        let server = RiftMcp::build_settled(&root, WorkspaceIndexLimits::default()).await?;
        search_after_population(&server, "beacon").await?;
        assert_eq!(
            stored_rows_answer_as_the_held_text(&server).await?,
            ["gone.txt", "notes.txt", "src/blob.rs", "src/huge.rs"]
        );

        fs::write(root.join("notes.txt"), "no more\nof the harbor lights\n")?;
        fs::write(
            root.join("src/new.rs"),
            "/// The harbor relay.\npub fn relay() {}\n",
        )?;
        fs::remove_file(root.join("gone.txt"))?;
        search_after_population(&server, "lights").await?;
        assert_eq!(
            stored_rows_answer_as_the_held_text(&server).await?,
            ["notes.txt", "src/blob.rs", "src/huge.rs", "src/new.rs"]
        );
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
            move |index, collection, cancellation, analyzer_revision| {
                gate.attach(index);
                LexicalLane::spawn_over(
                    gate,
                    crate::validation::lexical_double::UNBOUNDED,
                    collection,
                    cancellation,
                    analyzer_revision,
                )
            },
            None,
        )
        .await?;
        let server = assembled.supervised().await;
        double.release_one();
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            let published = current_publication(&server).await;
            if server.lexical.commit_state(published.reads.tree_revision())
                == LexicalCommitState::Settled
                && double.trigram_arrivals() > double.trigram_batches()
            {
                return Ok((server, double));
            }
            tokio::time::sleep(SEARCH_TIER_POLL).await;
        }
        Err("the lexical write never reached its held trigram batch".into())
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

    /// A read waits for held trigram batches, then answers from their indexed rows.
    #[tokio::test(start_paused = true)]
    async fn a_pattern_search_waits_for_the_trigram_batches() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = Box::pin(server_with_trigrams_held(directory.path(), "")).await?;
        let params: SearchParams =
            serde_json::from_value(json!({"pattern": r"harbor note 1\d\b", "target": "file"}))?;
        let mut read = Box::pin(server.answered_search(Parameters(params.clone())));
        tokio::select! {
            _ = &mut read => return Err("the read answered while its trigram batch was held".into()),
            () = tokio::time::sleep(Duration::from_millis(100)) => {},
        }
        double.release_trigrams();
        let answer = read.await?.0;
        assert_eq!(pattern_hits(&answer).len(), 10, "notes 10 to 19");
        assert_eq!(
            pattern_hits(&answer),
            pattern_hits(&scanned(&server, &params).await?)
        );
        Ok(())
    }

    /// A held trigram batch past the read deadline reports the shared indexing progress.
    #[tokio::test(start_paused = true)]
    async fn a_pattern_search_deadline_reports_the_held_trigram_batches() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = Box::pin(server_with_trigrams_held(directory.path(), "")).await?;
        let params: SearchParams =
            serde_json::from_value(json!({"pattern": r"harbor note 1\d\b", "target": "file"}))?;
        let progress = server
            .index_status()
            .await
            .progress_text(|count| count.to_string());
        let failure = super::LIST_DEADLINE
            .scope(
                RequestDeadline::starting(Duration::from_millis(100)),
                server.answered_search(Parameters(params.clone())),
            )
            .await
            .err()
            .ok_or("the held batch outlasts the deadline")?;
        let super::ToolFailure::Registered(failure, _) = failure else {
            return Err("a held trigram batch returns a registered failure".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        assert!(failure.to_string().contains(&progress), "{failure:?}");
        double.release_trigrams();
        let answer = server.answered_search(Parameters(params.clone())).await?.0;
        assert_eq!(pattern_hits(&answer).len(), 10, "notes 10 to 19");
        assert_eq!(
            pattern_hits(&answer),
            pattern_hits(&scanned(&server, &params).await?)
        );
        Ok(())
    }

    /// Restart with discovery and assembly handed to the test. No timer
    /// decides whether the search or the folder check ran first.
    async fn restart_checkout(root: &std::path::Path) -> TestResult<super::AssembledServer> {
        RiftMcp::assemble(
            super::absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            LexicalLane::spawn,
            None,
        )
        .await
        .map_err(Into::into)
    }

    async fn saved_checkout() -> TestResult<(tempfile::TempDir, rift_protocol::revision::Revision)>
    {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(root.join("old.rs"), "pub fn lighthouse() {}\n")?;
        rift_history::fixture::commit_all(root, "first");
        super::hermetic_workspace(root, "[global]\nenabled = false\n")?;
        let server =
            RiftMcp::build_settled_unwatched(root, WorkspaceIndexLimits::default()).await?;
        for name in ["beacon", "lighthouse"] {
            assert!(!run_search(&server, name).await?.results.is_empty());
        }
        let revision = current_publication(&server).await.reads.served_revision()?;
        stop_index_work(&server).await?;
        Ok((directory, revision))
    }

    #[tokio::test]
    async fn a_restart_answers_from_the_saved_revision_before_assembly() -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryReadResult};

        let (directory, revision) = Box::pin(saved_checkout()).await?;
        let restarted = Box::pin(restart_checkout(directory.path())).await?;
        let server = &restarted.server;
        let opening = current_publication(server).await;
        let progress = &opening
            .preparation
            .as_ref()
            .ok_or("the checkout is still opening")?
            .progress;
        let params = serde_json::from_value(json!({"query":"ASK {}"}))?;
        let mut read = Box::pin(server.search_query(Parameters(params)));
        let early = tokio::select! {
            result = &mut read => Some(result?),
            () = server.waiting_for_preparation.notified() => None,
        };
        let assembled = progress.symbols().unwrap_or_default();
        let work = crate::validation::discover_initial_workspace(&restarted.context)
            .await?
            .ok_or("discovery was cancelled")?;
        finish_preparation(&restarted, work).await?;
        let (answer, assembled) = match early {
            Some(answer) => (answer, assembled),
            None => (
                read.await?,
                progress.symbols().ok_or("the checkout contains a symbol")?,
            ),
        };
        assert_eq!(assembled, 0, "rows assembled before the first answer");
        let QueryReadResult::Results(result) = answer.0.result else {
            return Err("the saved revision should answer".into());
        };
        assert_eq!(result.answer, QueryAnswer::Boolean { value: true });
        assert_eq!(result.revision, Some(revision));
        assert!(progress.symbols().is_some_and(|count| count > 0));
        Ok(())
    }

    #[tokio::test]
    async fn a_restart_keeps_the_complete_search_generation_only_until_an_edit() -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryReadResult};

        let (directory, revision) = Box::pin(saved_checkout()).await?;
        let root = directory.path();
        let path = rift_index::WorkspaceContentCache::repository_database_path(root)?
            .ok_or("repository index")?;
        let db = rusqlite::Connection::open(path)?;
        // A projection gets a new id on every replacement, even when it
        // replaces the same number of documents.
        let saved = db.query_row("SELECT max(id) FROM repo_lexical_projections", [], |row| {
            row.get::<_, i64>(0)
        })?;
        let writes = || {
            db.query_row(
                "SELECT coalesce(sum(documents), 0) FROM repo_lexical_projections WHERE id > ?1",
                [saved],
                |row| row.get::<_, i64>(0),
            )
        };
        let restarted = Box::pin(restart_checkout(root)).await?;
        let work = crate::validation::discover_initial_workspace(&restarted.context)
            .await?
            .ok_or("discovery was cancelled")?;
        let server = &restarted.server;
        let values = serde_json::from_value(json!({
            "query": "SELECT ?value { VALUES ?value { 1 2 } } ORDER BY ?value"
        }))?;
        let answer = tokio::select! {
            result = server.search_query(Parameters(values)) => result?,
            () = server.waiting_for_preparation.notified() =>
                return Err("a query over its own values waited for assembly".into()),
        };
        let QueryReadResult::Results(result) = answer.0.result else {
            return Err("expected two values".into());
        };
        assert!(
            matches!(result.answer, QueryAnswer::Bindings { bindings, .. } if bindings.len() == 2)
        );
        assert_eq!(result.revision.as_ref(), Some(&revision));
        finish_preparation(&restarted, work).await?;
        assert_eq!(
            writes()?,
            0,
            "search rows written for the unchanged checkout"
        );
        assert_ne!(
            current_publication(server).await.reads.served_revision()?,
            revision
        );
        assert!(!run_search(server, "beacon").await?.results.is_empty());
        stop_index_work(server).await?;
        drop(restarted);

        fs::write(root.join("lib.rs"), "pub fn harbor() {}\n")?;
        let edited = Box::pin(restart_checkout(root)).await?;
        let server = &edited.server;
        let params = serde_json::from_value(json!({
            "query":"SELECT ?name { ?symbol a :Symbol; :name ?name }"
        }))?;
        let mut read = Box::pin(server.search_query(Parameters(params)));
        tokio::select! {
            _ = &mut read => return Err("unverified symbols answered before the folder check".into()),
            () = server.waiting_for_preparation.notified() => {}
        }
        let work = crate::validation::discover_initial_workspace(&edited.context)
            .await?
            .ok_or("discovery was cancelled")?;
        finish_preparation(&edited, work).await?;
        let answer = serde_json::to_string(&read.await?.0.result)?;
        assert!(
            answer.contains("harbor") && !answer.contains("beacon"),
            "{answer}"
        );
        assert!(writes()? > 0);
        assert_ne!(
            current_publication(server).await.reads.served_revision()?,
            revision
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_restart_checks_offline_edits_deletions_and_additions_before_search() -> TestResult {
        for search in [symbols_found_by, files_holding] {
            let (directory, _) = Box::pin(saved_checkout()).await?;
            let root = directory.path();
            fs::write(root.join("lib.rs"), "pub fn harbor() {}\n")?;
            fs::remove_file(root.join("old.rs"))?;
            fs::write(root.join("new.rs"), "pub fn compass() {}\n")?;
            let restarted = Box::pin(restart_checkout(root)).await?;
            let server = &restarted.server;

            // Answer a query with no project input before the first search
            // of the files. Both requests arrive before discovery starts.
            tokio::select! {
                rows = Box::pin(query_rows(server, "SELECT ?n { VALUES ?n { 1 } }")) =>
                    assert_eq!(rows?, Some(1)),
                () = server.waiting_for_preparation.notified() =>
                    return Err("a query over its own values waited for discovery".into()),
            }
            let query = search("beacon");
            let mut read = Box::pin(query_rows(server, &query));
            tokio::select! {
                answer = &mut read => return Err(format!("{query} answered early: {answer:?}").into()),
                () = server.waiting_for_preparation.notified() => {}
            }
            let work = crate::validation::discover_initial_workspace(&restarted.context)
                .await?
                .ok_or("discovery was cancelled")?;
            finish_preparation(&restarted, work).await?;
            assert_eq!(read.await?, Some(0), "{query}");
            for (name, count) in [("lighthouse", 0), ("harbor", 1), ("compass", 1)] {
                let query = search(name);
                assert_eq!(query_rows(server, &query).await?, Some(count), "{query}");
            }
            stop_index_work(server).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_repository_generation_satisfies_the_readiness_gate() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(root, "seed");
        super::hermetic_workspace(root, "")?;
        let server = RiftMcp::build_settled(root, WorkspaceIndexLimits::default()).await?;
        let answer = run_search(&server, "beacon").await?;
        assert!(!answer.results.is_empty());
        let published = current_publication(&server).await;
        assert!(server.repository_read(&published).await?.is_some());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_search_waits_until_the_lexical_commit_lands() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = server_over_gated_store(directory.path(), "").await?;
        let mut read = Box::pin(run_search(&server, "beacon"));
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(read.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        double.release_one();
        let answer = read.await?;
        assert!(
            answer.warnings.is_empty(),
            "the published store ranks the answer"
        );
        assert!(!answer.results.is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_search_deadline_reports_the_held_lexical_commit() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, _double) =
            server_over_gated_store(directory.path(), "[server]\ntimeouts.index = \"1s\"\n")
                .await?;
        let progress = server
            .index_status()
            .await
            .progress_text(|count| count.to_string());
        let params = serde_json::from_value(json!({"query": "beacon"}))?;
        let failure = server
            .answered_search(Parameters(params))
            .await
            .err()
            .ok_or("the commit stays held")?;
        let super::ToolFailure::Registered(failure, _) = failure else {
            return Err("a held lexical commit returns a registered failure".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        assert!(failure.to_string().contains(&progress), "{failure:?}");
        Ok(())
    }

    /// A module whose `caller` calls its other function, `callee`.
    fn calling_module(callee: &str) -> String {
        format!(
            "export function {callee}() {{ return 1; }}\n\
             export function caller() {{ return {callee}(); }}\n"
        )
    }

    /// The signals below establish the order. The watchdog covers setup and
    /// teardown too, in case a worker never reaches its signal.
    fn commit_read_watchdog(
        test: impl Future<Output = TestResult>,
    ) -> impl Future<Output = TestResult> {
        let test = Box::pin(test);
        async move { tokio::time::timeout(Duration::from_secs(180), test).await? }
    }

    async fn before_first_index(
        prepare: impl FnOnce(&std::path::Path) -> TestResult,
        ask: impl AsyncFnOnce(&RiftMcp) -> TestResult,
    ) -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        super::hermetic_workspace(root, "[global]\nenabled = false\n")?;
        prepare(root)?;
        let assembled = RiftMcp::assemble(
            super::absolute_root(root)?,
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
        let answer = tokio::select! {
            () = assembled.server.waiting_for_preparation.notified() => Err("the commit read asked for the first index".into()),
            result = Box::pin(ask(&assembled.server)) => result,
        };
        finish_preparation(&assembled, initial).await?;
        answer
    }

    #[tokio::test]
    async fn a_commit_answers_before_the_first_index_of_a_later_edit() -> TestResult {
        commit_read_watchdog(before_first_index(
            |root| {
                fs::write(root.join("index.ts"), calling_module("beacon"))?;
                rift_history::fixture::commit_all(root, "call beacon");
                fs::write(root.join("index.ts"), calling_module("saved"))?;
                Ok(())
            },
            async |server| {
                let query = "SELECT ?symbol { ?symbol a :Symbol; :name 'beacon' }";
                let (bindings, _) = answer_at_head(server, query).await?;
                assert!(bindings.to_string().contains("beacon"), "{bindings}");
                Ok(())
            },
        ))
        .await
    }

    #[tokio::test]
    async fn a_committed_template_keeps_its_owner_before_the_first_index() -> TestResult {
        commit_read_watchdog(before_first_index(
            |root| {
                fs::write(
                    root.join("package.json"),
                    r#"{"name":"beacon","version":"1.0.0"}"#,
                )?;
                fs::write(
                    root.join("page.ts"),
                    "import { Component } from '@angular/core';\n\
                     @Component({ selector: 'app-page', templateUrl: './page.html' })\n\
                     export class Page { title = 'page'; }\n",
                )?;
                fs::write(
                    root.join("page.html"),
                    "<h1 (click)=\"size()\">{{ title }}</h1>\n",
                )?;
                rift_history::fixture::commit_all(root, "add page");
                fs::write(root.join("page.html"), "<h2>{{ title }}</h2>\n")?;
                rift_history::fixture::commit_all(root, "edit heading");
                fs::write(root.join("page.ts"), "export class Page {}\n")?;
                Ok(())
            },
            async |server| {
                let params = serde_json::from_value(
                    json!({"from": "revision=HEAD~1", "to": "revision=HEAD"}),
                )?;
                let answer = server.change(Parameters(params)).await?.0;
                // The component still owns the template. Only the file changed.
                assert!(answer.warnings.is_empty(), "{answer:?}");
                assert_eq!(answer.total, 1, "{answer:?}");
                let [change] = answer.changes.as_slice() else {
                    return Err(format!("expected the template edit: {answer:?}").into());
                };
                assert_eq!(change.kind, rift_protocol::change::ChangeKind::Modified);
                assert!(change.symbol.is_none());
                assert!(change.submodule.is_none());
                assert!(change.unreadable_file.is_none() && change.unreadable_folder.is_none());
                for (side, context) in [(&change.before, &answer.from), (&change.after, &answer.to)]
                {
                    let side = side.as_ref().ok_or("template source")?;
                    let revision = context
                        .as_ref()
                        .and_then(|context| context.commit.as_deref())
                        .ok_or("selected commit")?;
                    assert_eq!(side.path, "page.html");
                    assert_eq!(
                        side.source.target(),
                        &rift_protocol::identity::SourceTarget::Path("page.html".into())
                    );
                    assert_eq!(side.source.selector("revision"), Some(revision));
                    assert!(side.source.range().is_none() && side.line.is_none());
                }
                Ok(())
            },
        ))
        .await
    }

    /// The publication has harbor, the commit has lantern, and the next edit
    /// has saved. Keep the edit in capture until the question answers.
    async fn during_later_edit(ask: impl AsyncFnOnce(&RiftMcp, &str) -> TestResult) -> TestResult {
        commit_read_watchdog(with_edit_held(ask)).await
    }

    async fn with_edit_held(ask: impl AsyncFnOnce(&RiftMcp, &str) -> TestResult) -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        super::hermetic_workspace(
            root,
            "[global]\nenabled = false\n[server]\nlimits.cpu = 2\n",
        )?;
        let file = root.join("index.ts");
        fs::write(&file, calling_module("harbor"))?;
        rift_history::fixture::commit_all(root, "call harbor");
        let assembled = unsupervised_server(root).await?;
        let server = &assembled.server;
        server.search_index_ready().await?;
        fs::write(&file, calling_module("lantern"))?;
        rift_history::fixture::commit_all(root, "call lantern");
        let commit = rift_history::Repository::open(root)?
            .resolve("HEAD")?
            .commit_id();
        fs::write(&file, calling_module("saved"))?;
        server
            .validation
            .observe_paths([CoreProjectPath::new("index.ts")?])?;
        let (capture, mut started, release) = crate::validation::tests::held_capture();
        let request = server.validation.take_pending();
        let mut build = Box::pin(rebuild_workspace(&assembled.context, request, capture));
        tokio::select! {
            result = &mut build => return Err(format!("the edit ended before capture: {result:?}").into()),
            begun = started.recv() => begun.ok_or("the edit must start")?,
        }
        let captured = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&captured);
        server.force_capture(move |_| {
            signal.notify_one();
            errors::server::read_cancelled().fail()
        });
        let answer = tokio::select! {
            biased;
            () = captured.notified() => Err("the commit read asked to capture the checkout".into()),
            result = Box::pin(ask(server, &commit)) => result,
        };
        // A capture can ask for another turn to rebuild the whole checkout.
        release.send(())?;
        loop {
            tokio::select! {
                result = &mut build => {
                    result?;
                    break;
                }
                Some(()) = started.recv() => release.send(())?,
            }
        }
        answer
    }

    const LANTERN: &str = "rift://symbol/typescript/index#lantern";

    #[tokio::test]
    async fn symbols_at_a_commit_answer_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, commit| {
            let params =
                serde_json::from_value(json!({"symbol": LANTERN, "context": "revision=HEAD"}))?;
            let answer = server
                .symbols(Parameters(params), rmcp::model::Extensions::new())
                .await?
                .0;
            let [source] = answer.symbols[0].sources.as_slice() else {
                return Err("lantern has one declaration".into());
            };
            assert_eq!(source.source.selector("revision"), Some(commit));
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn explicit_source_revisions_share_the_head_of_the_context() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        super::hermetic_workspace(root, "[global]\nenabled = false\n")?;
        fs::write(root.join("index.ts"), calling_module("lantern"))?;
        rift_history::fixture::commit_all(root, "first");
        let server =
            RiftMcp::build_settled_unwatched(root, WorkspaceIndexLimits::default()).await?;
        let params: rift_protocol::mcp_sources::SourcesParams = serde_json::from_value(json!({
            "context": "revision=HEAD",
            "source": "rift://source?namespace=local&revision=HEAD&path=index.ts"
        }))?;
        crate::context::QueryRevisions::scope(async {
            let (commit, context, worktree) = server
                .call_context_worktree(params.context.as_ref(), true)
                .await?;
            fs::write(root.join("index.ts"), calling_module("harbor"))?;
            rift_history::fixture::commit_all(root, "second");
            let result = server
                .read_sources(&params, (commit.as_ref(), false), &worktree)
                .await?;
            let [rift_protocol::mcp_sources::SourceEntry::Lines(page)] = result.sources.as_slice()
            else {
                return Err("expected source lines".into());
            };
            assert_eq!(page.source.selector("revision"), context.commit.as_deref());
            assert_eq!(page.text, calling_module("lantern").trim_end());
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn sources_at_a_commit_answer_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, commit| {
            let params = serde_json::from_value(json!({
                "source": "rift://source?namespace=local&path=index.ts", "context": "revision=HEAD"
            }))?;
            let answer = server.sources(Parameters(params)).await?.0;
            let [rift_protocol::mcp_sources::SourceEntry::Lines(page)] = answer.sources.as_slice()
            else {
                return Err("the committed source has one page".into());
            };
            assert_eq!(page.source.selector("revision"), Some(commit));
            assert_eq!(page.text, calling_module("lantern").trim_end());
            let bytes = server.read_source_resource(page.source.as_str()).await?;
            let [rmcp::model::ResourceContents::TextResourceContents { text, .. }] =
                bytes.contents.as_slice()
            else {
                return Err("expected the committed source as text".into());
            };
            assert_eq!(text, &calling_module("lantern"));
            Ok(())
        })
        .await
    }

    async fn finds_committed_target(server: &RiftMcp, request: serde_json::Value) -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryReadResult, RdfTerm};

        let params = serde_json::from_value(request)?;
        let answer = server.search_query(Parameters(params)).await?.0;
        let QueryReadResult::Results(result) = answer.result else {
            return Err("the search must return committed bindings".into());
        };
        let QueryAnswer::Bindings { bindings, .. } = &result.answer else {
            return Err("expected SELECT bindings".into());
        };
        assert!(
            bindings.iter().any(|row| matches!(
                row.get("target"), Some(RdfTerm::Iri { value }) if value == LANTERN
            )),
            "{bindings:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn search_at_a_commit_answers_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, _| {
            finds_committed_target(
                server,
                json!({
                    "query": "SELECT ?target { ?caller :calls ?target }",
                    "context": "revision=HEAD"
                }),
            )
            .await
        })
        .await
    }

    #[tokio::test]
    async fn a_nested_search_at_a_commit_answers_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, _| {
            finds_committed_target(
                server,
                json!({
                    "query": "SELECT ?target { SERVICE :search { ?hit :query 'lantern'; \
                              :target 'symbol'; :context 'revision=HEAD'; :symbol ?target } }"
                }),
            )
            .await
        })
        .await
    }

    #[tokio::test]
    async fn a_service_resolves_a_constant_in_its_commit_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, _| {
            use rift_protocol::query::{QueryAnswer, QueryReadResult};

            let params = serde_json::from_value(json!({
                "query": "SELECT ?hit { SERVICE :search { ?hit :query 'lantern'; \
                          :target 'symbol'; :context 'revision=HEAD'; \
                          :symbol <rift://symbol/typescript/index#lantern> } }"
            }))?;
            let result = server.search_query(Parameters(params)).await?.0.result;
            let QueryReadResult::Results(answer) = result else {
                return Err(format!("lantern must resolve at HEAD: {result:?}").into());
            };
            assert!(matches!(&answer.answer, QueryAnswer::Bindings { bindings, .. } if !bindings.is_empty()), "{answer:?}");
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn a_ranked_flow_at_a_commit_answers_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, _| {
            finds_committed_target(
                server,
                json!({
                    "query": "SELECT DISTINCT ?target { SERVICE :flows { \
                              ?flow :context 'revision=HEAD'; :query 'caller'; :steps ?step . \
                              ?step :index ?index; :value ?target } }"
                }),
            )
            .await
        })
        .await
    }

    #[tokio::test]
    async fn a_directed_flow_at_a_commit_answers_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, _| {
            let request = json!({
                "query": "SELECT DISTINCT ?target { SERVICE :flows { \
                          ?flow :context 'revision=HEAD'; \
                          :from <rift://symbol/typescript/index#caller>; :steps ?step . \
                          ?step :index ?index; :value ?target } }"
            });
            finds_committed_target(server, request).await
        })
        .await
    }

    #[tokio::test]
    async fn a_commit_read_observes_history_disabled_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, commit| {
            super::hermetic_workspace(
                &server.root,
                "[global]\nenabled = false\n[server]\nlimits.cpu = 2\n[providers.history]\nenabled = false\n",
            )?;
            let params = serde_json::from_value(json!({
                "query": "lantern", "revision": rift_protocol::revision::Revision::commit(commit)?
            }))?;
            let result = server.answered_search(Parameters(params)).await;
            let Err(super::ToolFailure::Registered(failure, _)) = result else {
                return Err("the new policy must refuse the commit".into());
            };
            assert_eq!(
                failure.registered().slug(),
                errors::server::read_unsupported::SLUG
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn a_commit_message_search_observes_history_disabled_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, _| {
            super::hermetic_workspace(&server.root, "[providers.history]\nenabled = false\n")?;
            let params = serde_json::from_value(json!({
                "query": "SELECT ?message { SERVICE :search { ?hit :query 'lantern'; :target 'commit'; \
                          :hit ?entry . ?entry :commit ?commit . ?commit :message ?message } }"
            }))?;
            let Err(super::ToolFailure::Registered(failure, _)) = server.search_query(Parameters(params)).await else {
                return Err("history was disabled before the service started".into());
            };
            assert_eq!(failure.registered().slug(), errors::server::read_unsupported::SLUG);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn a_commit_search_checks_settings_before_held_history() -> TestResult {
        commit_read_watchdog(async {
            let (_directory, server, held) = server_with_history_held().await?;
            super::hermetic_workspace(&server.root, "[providers.history]\nenabled = false\n")?;
            let params = serde_json::from_value(json!({"target":"commit", "query":"beacon"}))?;
            let answer = server.answered_search(Parameters(params)).await;
            held.release();
            let Err(super::ToolFailure::Registered(failure, _)) = answer else {
                return Err("disabled history must be refused before the fill".into());
            };
            assert_eq!(
                failure.registered().slug(),
                errors::server::read_unsupported::SLUG
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn a_staged_commit_search_refuses_conflicting_selectors_before_held_history() -> TestResult
    {
        commit_read_watchdog(async {
            let (_directory, server, held) = server_with_history_held().await?;
            let params = serde_json::from_value(json!({
                "target": "commit", "query": "beacon",
                "revision": rift_protocol::revision::Revision::staged()
            }))?;
            let answer = Box::pin(server.retrieval_response(
                params,
                None,
                0,
                crate::transport::ANSWER_BYTES_MAX,
            ))
            .await;
            held.release();
            let Err(super::ToolFailure::Registered(failure, _)) = answer else {
                return Err("a commit search cannot select staged files".into());
            };
            assert_eq!(
                failure.registered().slug(),
                errors::server::read_invalid::SLUG
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn a_kept_commit_page_observes_new_settings_before_a_watch_event() -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryReadResult};

        commit_read_watchdog(async {
            let directory = tempfile::tempdir()?;
            let root = directory.path();
            rift_history::fixture::init(root);
            super::hermetic_workspace(root, "[global]\nenabled = false\n")?;
            fs::write(root.join("index.ts"), calling_module("lantern"))?;
            rift_history::fixture::commit_all(root, "call lantern");
            let commit = rift_history::Repository::open(root)?.resolve("HEAD")?.commit_id();
            let assembled = unsupervised_server(root).await?;
            let server = &assembled.server;
            let epoch = server.validation.observed_epoch();
            let mut params = query_at_head(
                "SELECT ?symbol { ?symbol a :Symbol; :kind 'function' } ORDER BY ?symbol",
            )?;
            params.revision = Some(rift_protocol::revision::Revision::commit(&commit)?);
            params.max_results = 1;
            let first = server.graph_query(params.clone()).await?.0.result;
            let QueryReadResult::Results(first) = first else {
                return Err("expected the first of several committed symbols".into());
            };
            assert!(first.pagination.as_ref().is_some_and(|page| page.pages > 1), "{first:?}");
            assert!(first.view.is_some(), "the first page must be kept");
            super::hermetic_workspace(root, "[global]\nenabled = false\n[source]\nexclude = ['index.ts']\n")?;
            server.force_capture(|_| errors::server::read_cancelled().fail());
            let next = server.graph_query(params).await?.0.result;
            assert_eq!(server.validation.observed_epoch(), epoch);
            match next {
                QueryReadResult::Results(result) => {
                    assert!(matches!(&result.answer, QueryAnswer::Bindings { bindings, .. } if bindings.is_empty()), "{result:?}");
                }
                QueryReadResult::Unavailable(rift_protocol::search_read::SearchUnavailable::Unavailable { reason, .. }) => {
                    assert_eq!(reason, rift_protocol::symbol_read::SymbolUnavailableReason::NoResultsFound);
                }
            }
            Ok(())
        })
        .await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_commit_resource_checks_the_repository_again_inside_the_worker() -> TestResult {
        use std::sync::atomic::{AtomicUsize, Ordering};

        commit_read_watchdog(async {
            let directory = tempfile::tempdir()?;
            let root = directory.path();
            rift_history::fixture::init(root);
            super::hermetic_workspace(root, "")?;
            fs::write(root.join("index.ts"), calling_module("lantern"))?;
            rift_history::fixture::commit_all(root, "call lantern");
            let assembled = unsupervised_server(root).await?;
            let checks = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&checks);
            let git = root.join(".git");
            let moved = root.join("original");
            let replace = move |_: &tokio_util::sync::CancellationToken| {
                // Git checks cancellation on both sides of the byte read.
                if observed.fetch_add(1, Ordering::Relaxed) == 1 {
                    fs::rename(&git, &moved)
                        .expect("move the Git directory after reading the bytes");
                    fs::create_dir(&git).expect("replace the Git directory");
                }
            };
            let commit = rift_history::Repository::open(root)?
                .resolve("HEAD")?
                .commit_id();
            let uri = format!("rift://source?namespace=local&revision={commit}&path=index.ts");
            let read = assembled.server.read_source_resource(&uri);
            let answer = super::source::BYTE_READ
                .scope(Arc::new(replace), read)
                .await;
            assert!(checks.load(Ordering::Relaxed) >= 2);
            assert!(
                answer.is_err(),
                "the original repository moved during the read"
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn edges_at_a_commit_answer_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, _| {
            let params = serde_json::from_value(json!({
                "symbol": "rift://symbol/typescript/index#caller",
                "direction": "out",
                "context": "revision=HEAD"
            }))?;
            let answer = server.edges(Parameters(params)).await?.0;
            let outgoing = answer.symbols[0]
                .edges
                .outgoing
                .as_ref()
                .ok_or("outgoing edges")?;
            assert!(
                outgoing
                    .items
                    .iter()
                    .any(|edge| edge.kind == "calls" && edge.symbol.as_str() == LANTERN),
                "{outgoing:?}"
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn change_between_commits_answers_during_a_later_edit() -> TestResult {
        during_later_edit(async |server, _| {
            let params =
                serde_json::from_value(json!({"from": "revision=HEAD~1", "to": "revision=HEAD"}))?;
            let answer = server.change(Parameters(params)).await?.0;
            assert!(
                answer.changes.iter().any(|entry| entry.kind
                    == rift_protocol::change::ChangeKind::Added
                    && entry
                        .symbol
                        .as_ref()
                        .is_some_and(|symbol| symbol.as_str() == LANTERN)),
                "{answer:?}"
            );
            Ok(())
        })
        .await
    }

    /// What each tool that reads the published tree alone answers about `callee` of
    /// [`calling_module`] in `index.ts`, beside the tool's name.
    async fn publication_answers(
        server: &RiftMcp,
        callee: &str,
    ) -> TestResult<Vec<(&'static str, serde_json::Value)>> {
        let callee = format!("rift://symbol/typescript/index#{callee}");
        let origin = "rift://symbol/typescript/index#caller";
        let symbols = serde_json::from_value(json!({"symbol": callee}))?;
        let edges = serde_json::from_value(json!({"symbol": origin, "direction": "out"}))?;
        let flows = serde_json::from_value(json!({"from": origin, "to": callee}))?;
        let sources = serde_json::from_value(
            json!({"source": "rift://source?namespace=local&path=index.ts"}),
        )?;
        let change = serde_json::from_value(json!({"from": "revision=HEAD"}))?;
        let search = serde_json::from_value(
            json!({"query": "SELECT ?name { ?symbol a :Symbol; :name ?name }"}),
        )?;
        let symbols = server
            .symbols(Parameters(symbols), rmcp::model::Extensions::new())
            .await?
            .0;
        let edges = server.edges(Parameters(edges)).await?.0;
        let flows = serde_json::to_value(server.flows(Parameters(flows)).await?.0)?;
        let sources = server.sources(Parameters(sources)).await?.0;
        let change = server.change(Parameters(change)).await?.0;
        let search = server.search_query(Parameters(search)).await?.0;
        Ok(vec![
            ("symbols", serde_json::to_value(symbols)?),
            ("edges", serde_json::to_value(edges)?),
            // The answer echoes both ends beside its flows, so the flows alone count.
            ("flows", flows["flows"].clone()),
            ("sources", serde_json::to_value(sources)?),
            ("change", serde_json::to_value(change)?),
            ("search", serde_json::to_value(search.result)?),
        ])
    }

    /// The tools that read the published tree alone answer an edit while its search commit
    /// is held. A search, a pattern and a search inside a query wait for that commit, so
    /// none answers from the rows before the edit.
    #[tokio::test(start_paused = true)]
    async fn only_a_search_waits_for_the_search_commit_of_an_edit() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        fs::write(root.join("index.ts"), calling_module("harbor"))?;
        rift_history::fixture::commit_all(&root, "seed");
        let (server, double) = server_over_gated_store(&root, "").await?;
        double.release_one();
        search_after_population(&server, "harbor").await?;
        let commits = double.calls().len();

        fs::write(root.join("index.ts"), calling_module("lantern"))?;
        for (tool, answer) in Box::pin(publication_answers(&server, "lantern")).await? {
            assert!(
                answer.to_string().contains("lantern"),
                "{tool} answers the edited tree: {answer}"
            );
        }
        double.calls_within_bound(commits + 1).await?;

        let text = serde_json::from_value(json!({"query": "lantern"}))?;
        let pattern = serde_json::from_value(json!({"pattern": r"lant\w+\(", "target": "file"}))?;
        let inside = serde_json::from_value(json!({
            "query": "SELECT ?symbol { SERVICE :search { \
                      ?hit :query 'lantern'; :target 'symbol'; :symbol ?symbol } }"
        }))?;
        let mut text = Box::pin(server.answered_search(Parameters(text)));
        let mut pattern = Box::pin(server.answered_search(Parameters(pattern)));
        let mut inside = Box::pin(server.search_query(Parameters(inside)));
        tokio::select! {
            _ = &mut text => return Err("a search answered before its commit".into()),
            _ = &mut pattern => return Err("a pattern answered before its commit".into()),
            _ = &mut inside => return Err("a query's search answered before its commit".into()),
            () = tokio::time::sleep(Duration::from_millis(100)) => {},
        }

        double.release_one();
        let (text, pattern, inside) = tokio::join!(text, pattern, inside);
        for answer in [text?.0, pattern?.0] {
            let paths = answer
                .results
                .iter()
                .filter_map(|hit| hit.path.as_ref())
                .map(|path| path.0.as_str())
                .collect::<Vec<_>>();
            assert!(paths.contains(&"index.ts"), "{paths:?}");
        }
        let inside = serde_json::to_value(inside?.0.result)?;
        assert!(inside.to_string().contains("index#lantern"), "{inside}");
        Ok(())
    }

    /// A search commit that failed fails a ranked search, and no `pattern` search and no
    /// other read of the published tree, which holds the whole answer without the rows.
    #[tokio::test(start_paused = true)]
    async fn a_failed_search_commit_fails_a_search_and_no_symbol_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        fs::write(root.join("index.ts"), calling_module("harbor"))?;
        rift_history::fixture::commit_all(&root, "seed");
        let (server, double) = server_over_gated_store(&root, "").await?;
        let revision = current_publication(&server)
            .await
            .reads
            .tree_revision()
            .to_owned();
        double.refuse_changes();
        double.release_one();
        let mut owed = false;
        for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
            let state = server.lexical.commit_state(&revision);
            owed = matches!(state, LexicalCommitState::Owed { .. });
            if owed {
                break;
            }
            tokio::time::sleep(SEARCH_TIER_POLL).await;
        }
        assert!(owed, "the store refused the commit");

        for (tool, answer) in Box::pin(publication_answers(&server, "harbor")).await? {
            // The file is as HEAD holds it, so `change` answers without naming it.
            if tool != "change" {
                assert!(answer.to_string().contains("harbor"), "{tool}: {answer}");
            }
        }
        let params = serde_json::from_value(json!({"pattern": "harbor", "target": "file"}))?;
        let matched = server.answered_search(Parameters(params)).await?.0;
        assert!(
            answered_paths(&matched).contains(&"index.ts"),
            "{matched:?}"
        );
        let params = serde_json::from_value(json!({"query": "harbor"}))?;
        let failure = super::LIST_DEADLINE
            .scope(
                RequestDeadline::starting(Duration::from_millis(100)),
                server.answered_search(Parameters(params)),
            )
            .await
            .err()
            .ok_or("the store misses the rows of the served tree")?;
        let super::ToolFailure::Registered(failure, _) = failure else {
            return Err("a missed commit returns a registered failure".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn search_index_ready_reports_a_refused_trigram_batch() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = server_over_gated_store(directory.path(), "").await?;
        double.refuse_trigrams();
        double.release_one();
        server.lexical_committed().await?;
        tokio::time::pause();
        let failure = tokio::time::timeout(Duration::from_secs(121), server.search_index_ready())
            .await?
            .expect_err("the refused batch needs another write");
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        assert!(failure.detail().contains("trigram"), "{failure}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn index_status_tracks_pending_lexical_commit() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (server, double) = server_over_gated_store(directory.path(), "").await?;
        assert!(server.index_status().await.indexing);
        double.release_one();
        server.search_index_ready().await?;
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
        assert!(ranked.warnings.is_empty());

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

    /// HTTP request parts carry the deadline taken before opening, with no new budget.
    #[tokio::test(start_paused = true)]
    async fn http_readiness_inherits_the_opening_deadline() -> TestResult {
        let deadline = RequestDeadline::starting(REQUEST_DEADLINE_TEST_BUDGET);
        let mut request = axum::http::Request::new(());
        request.extensions_mut().insert(deadline);
        let (parts, ()) = request.into_parts();
        let mut extensions = rmcp::model::Extensions::new();
        extensions.insert(parts);
        tokio::time::advance(REQUEST_DEADLINE_TEST_BUDGET / 2).await;
        let inherited = RequestDeadline::from_http(&extensions).ok_or("HTTP deadline")?;
        assert_eq!(inherited.at(), deadline.at());
        assert_eq!(inherited.remaining(), REQUEST_DEADLINE_TEST_BUDGET / 2);
        tokio::time::advance(REQUEST_DEADLINE_TEST_BUDGET).await;
        assert!(
            inherited.is_spent(),
            "opening and readiness spend one budget"
        );
        Ok(())
    }

    /// The whole budget a stalled publication wait reports, and the bound the wait itself
    /// ends at: the remainder of the deadline the request carries.
    const STALLED_PUBLICATION_BUDGET: Duration = Duration::from_secs(1);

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
            .published_workspace(
                rift_protocol::error::ErrorPhase::Read,
                deadline,
                crate::server::StoreRead::Rows,
            )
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
            answer.warnings.is_empty(),
            "matching content must answer cleanly: {:?}",
            answer.warnings
        );
        Ok(())
    }

    /// The server watches no path, so the epoch the detail names is the one the initial
    /// build published.
    #[tokio::test]
    async fn a_stall_reports_the_published_index_progress() -> TestResult {
        let (_directory, assembled) = unsupervised_fixture().await?;

        let detail = assembled
            .server
            .readiness_stall(Duration::from_millis(25), None)
            .await;
        let progress = assembled
            .server
            .index_status()
            .await
            .progress_text(|count| count.to_string());
        assert!(detail.contains(&progress), "{detail}");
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
        let answer = server.read_map("rift://map", OutputPolicy::All).await?;
        assert_eq!(answer.contents.len(), 2, "{:?}", answer.contents);
        let compact = resource_compact_text(&answer, "rift://map")?;
        assert!(compact.starts_with("workspace"), "{compact}");
        let body: serde_json::Value =
            serde_json::from_str(&resource_json_text(&answer, "rift://map")?)?;
        assert!(body["languages"].is_array(), "{body}");
        Ok(())
    }

    #[tokio::test]
    async fn an_unchanged_folder_check_keeps_the_next_page_of_the_proxy_map() -> TestResult {
        use rift_protocol::map::{MAP_HUBS_MAX, MapHub};
        use rift_protocol::read::{ExactKind, SymbolAddress};

        let (_directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let mut map = server
            .known_dependency_context()
            .await
            .workspace_map()
            .clone();
        map.hubs.clear();
        for index in 0..=MAP_HUBS_MAX {
            map.hubs.push(MapHub {
                symbol: SymbolAddress::parse(&format!("rift://symbol/rust/app#item{index}"))?,
                kind: ExactKind("function".to_owned()),
                references: MAP_HUBS_MAX + 1 - index,
            });
        }
        map.referenced_symbols = map.hubs.len();
        let last = map.hubs.last().ok_or("missing last hub")?.clone();
        server.install_test_map(map.into()).await;
        let first = server.read_map("rift://map", OutputPolicy::All).await?;
        let body: serde_json::Value =
            serde_json::from_str(&resource_json_text(&first, "rift://map")?)?;
        let next = body["pagination"]["next"]
            .as_str()
            .ok_or("missing next page")?;

        // Run the whole-folder observation between pages, without waiting for the timer.
        let validation = &assembled.context.validation;
        validation.observe_whole_workspace()?;
        let outcome = rebuild_workspace(
            &assembled.context,
            validation.take_pending(),
            workspace_capture(),
        )
        .await?;
        let second = server.read_map(next, OutputPolicy::All).await?;
        let page: serde_json::Value = serde_json::from_str(&resource_json_text(&second, next)?)?;
        assert_eq!(outcome, RebuildOutcome::Unchanged);
        assert_eq!(page["revision"], body["revision"]);
        assert_eq!(page["hubs"], json!([last]));
        Ok(())
    }

    #[tokio::test]
    async fn map_counts_and_settings_follow_the_published_configuration() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;

        let first = server.read_map("rift://map", OutputPolicy::All).await?;
        super::hermetic_workspace(directory.path(), "[languages.rust]\nenabled = false\n")?;
        fs::write(directory.path().join("late.rs"), "pub fn late() {}\n")?;
        assembled.context.validation.observe_whole_workspace()?;
        let pending = assembled.context.validation.take_pending();
        assert_eq!(
            rebuild_workspace(&assembled.context, pending, workspace_capture()).await?,
            RebuildOutcome::Published
        );
        let next = server.read_map("rift://map", OutputPolicy::All).await?;
        let json = resource_json_text(&next, "rift://map")?;
        assert_ne!(json, resource_json_text(&first, "rift://map")?);

        let value: serde_json::Value = serde_json::from_str(&json)?;
        let rust = value["languages"]
            .as_array()
            .and_then(|languages| {
                languages
                    .iter()
                    .find(|language| language["language"] == "rust")
            })
            .ok_or("map reports Rust configuration and counts")?;
        assert_eq!(rust["files"], 0);
        assert_eq!(rust["symbols"], 0);
        assert_eq!(rust["enabled"], false);

        Ok(())
    }

    /// Parenthesis nesting past the shipped syntax depth bound of 512.
    const DEEP_NESTING: usize = 600;

    /// A Rust source whose syntax tree spans two depth bands.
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
    async fn a_deep_file_serves_its_declarations_without_an_omission() -> TestResult {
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
        let held = serde_json::to_value(search_after_population(&server, "deep").await?)?;
        assert!(
            hit_paths(&held).contains(&"src/deep.rs"),
            "the deep file's text answers search: {held:#}"
        );

        assert_eq!(search_symbols(&server, "deep").await?.results.len(), 1);
        cancellation.cancel();
        drain_task.await?;
        let records = store
            .reader()
            .connect()?
            .recent(&rift_tracing::LogQuery::newest(500))?;
        let text = format!("{records:?}");
        assert!(!text.contains("file held unparsed in the index"), "{text}");
        assert!(
            !text.contains("syntax tree depth exceeds accepted limit"),
            "{text}"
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
        let waiting = run_search(&server, "beacon");
        tokio::pin!(waiting);
        std::future::poll_fn(|context| {
            use std::future::Future as _;
            assert!(waiting.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        release.send(())?;
        compaction.await??;
        let answer = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .map_err(|_| "the released compaction must let the read answer")??;
        let answer = serde_json::to_value(answer)?;
        assert!(hit_paths(&answer).contains(&"src/lib.rs"), "{answer:#}");

        Ok(())
    }

    /// Stops the index supervisor and waits until every blocking operation has returned its
    /// permit to its lane. Cancelling the supervisor leaves a scan already on the pool running to
    /// its end, so only the returned permits say that no scan can still write a record.
    async fn stop_index_work(server: &RiftMcp) -> TestResult {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        server.index_supervisor().shutdown(deadline).await?;
        let workers = u32::try_from(server.server_configuration().await.limits.cpu)?;
        let reads = server.lanes.read.operations.acquire_many(workers);
        drop(tokio::time::timeout_at(deadline, reads).await??);
        let collection = server.lanes.collection.operations.acquire_many(workers);
        drop(tokio::time::timeout_at(deadline, collection).await??);
        Ok(())
    }

    #[tokio::test]
    async fn a_file_past_max_file_answers_without_a_warning() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        let wide = format!("pub fn wide() {{}}\n{}", "// wide_marker\n".repeat(8));
        assert!(wide.len() > 128);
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

        assert_eq!(search_symbols(&server, "wide").await?.results.len(), 1);
        stop_index_work(&server).await?;
        cancellation.cancel();
        drain_task.await?;
        let records = store
            .reader()
            .connect()?
            .recent(&rift_tracing::LogQuery::newest(500).for_component("index"))?;
        let text = format!("{records:?}");
        assert!(!text.contains("file held unparsed in the index"), "{text}");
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

    /// Files past either boundary answer by text and declaration.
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
            "both files parse: {:?}",
            answer.warnings
        );
        assert_eq!(search_symbols(&server, "BLOB").await?.results.len(), 1);
        let huge = search_symbols(&server, "HUGE").await?;
        assert_eq!(huge.results.len(), 1);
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

    /// Asserts that `word` is found in the file at `path` alone, at `line`.
    async fn assert_found_in(server: &RiftMcp, word: &str, path: &str, line: u64) -> TestResult {
        search_after_population(server, word).await?;
        let params: SearchParams =
            serde_json::from_value(json!({"query": word, "target": "file"}))?;
        let answer = server.answered_search(Parameters(params)).await?.0;
        let found: Vec<_> = answer
            .results
            .iter()
            .map(|hit| (hit.path.as_ref().map(|path| path.0.as_str()), hit.line))
            .collect();
        assert_eq!(found, [(Some(path), Some(line))], "{word}: {answer:?}");
        Ok(())
    }

    /// Serves a split `guide.txt` beside a file called `guide.txt#1`, which is like the name
    /// of a part, and finds the words of both under their own names, also after an edit of
    /// each. The second file is within `max_chunk` first and past it after its edit.
    async fn assert_names_like_parts_stay_apart(in_repository: bool) -> TestResult {
        const NAMED_LIKE_A_PART: &str = "guide.txt#1";
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let filler = "one more line of plain text\n".repeat(40);
        let long = |first: &str, last: &str| format!("{first}\n{filler}{last}\n");
        super::hermetic_workspace(root, "[search.text]\nmax_chunk = \"1kb\"\n")?;
        fs::write(root.join("guide.txt"), long("albatross", "lanternfish"))?;
        fs::write(root.join(NAMED_LIKE_A_PART), "marmalade\n")?;
        if in_repository {
            rift_history::fixture::init(root);
            rift_history::fixture::commit_all(root, "two guides");
        }
        let server = RiftMcp::build_settled(root, WorkspaceIndexLimits::default()).await?;
        assert_found_in(&server, "albatross", "guide.txt", 1).await?;
        assert_found_in(&server, "lanternfish", "guide.txt", 42).await?;
        assert_found_in(&server, "marmalade", NAMED_LIKE_A_PART, 1).await?;

        fs::write(root.join("guide.txt"), long("albatross", "cuttlefish"))?;
        assert_found_in(&server, "cuttlefish", "guide.txt", 42).await?;
        assert_found_in(&server, "marmalade", NAMED_LIKE_A_PART, 1).await?;

        fs::write(root.join(NAMED_LIKE_A_PART), long("chutney", "periwinkle"))?;
        assert_found_in(&server, "chutney", NAMED_LIKE_A_PART, 1).await?;
        assert_found_in(&server, "periwinkle", NAMED_LIKE_A_PART, 42).await?;
        assert_found_in(&server, "albatross", "guide.txt", 1).await?;
        assert_found_in(&server, "cuttlefish", "guide.txt", 42).await?;
        Ok(())
    }

    #[tokio::test]
    async fn names_like_parts_stay_apart_in_a_folder() -> TestResult {
        assert_names_like_parts_stay_apart(false).await
    }

    #[tokio::test]
    async fn names_like_parts_stay_apart_in_a_repository() -> TestResult {
        assert_names_like_parts_stay_apart(true).await
    }

    /// Under `large_files = "skip"`, a file past `max_chunk` leaves text search and an
    /// answer whose `paths` reach it counts it in `large_file_skipped`, while its
    /// declarations still answer `symbols` across syntax parts.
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
        let id = super::declared_fqdn(&published.reads, "BLOB")?;
        let request = serde_json::from_value(symbol_request(&id)?)?;
        drop(published);
        let super::Json(mut symbols) = server
            .symbols(Parameters(request), rmcp::model::Extensions::default())
            .await
            .map_err(rmcp::ErrorData::from)?;
        let found = symbols.symbols.remove(0);
        assert_eq!(found.name.as_deref(), Some("BLOB"));
        assert_eq!(found.sources.len(), 1);
        let uri = found.sources[0].source.clone();
        assert_eq!(
            uri.target(),
            &rift_protocol::identity::SourceTarget::Path("src/blob.rs".into())
        );
        let resource = server.read_source_resource(&uri.to_string()).await?;
        let [
            rmcp::model::ResourceContents::TextResourceContents {
                uri: returned,
                text,
                ..
            },
        ] = resource.contents.as_slice()
        else {
            return Err("BLOB source bytes".into());
        };
        assert_eq!(returned, &uri.to_string());
        assert!(
            matches!(uri.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "src/blob.rs")
        );
        assert!(text.contains("BLOB"), "{text}");
        assert_eq!(search_symbols(&server, "HUGE").await?.results.len(), 1);
        assert!(search_symbols(&server, "hhhh").await?.results.is_empty());
        let params = serde_json::from_value(json!({"pattern": "H.GE", "target": "all"}))?;
        let answer = server.answered_search(Parameters(params)).await?.0;
        assert_eq!(answer.results.len(), 1, "{answer:?}");
        assert!(matches!(
            answer.results[0].hit,
            rift_protocol::read::SearchHitTarget::Symbol { .. }
        ));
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
                    .with_arguments(arguments(&symbol_request(&id)?)?),
            )
            .await?;
        assert_ne!(response.is_error, Some(true));
        for (parameters, code) in symbol_failure_requests(&id)? {
            let refused = client
                .call_tool(
                    CallToolRequestParams::new("symbols").with_arguments(arguments(&parameters)?),
                )
                .await?;
            assert_error_result(&refused, code)?;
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
        for identity in ["rift.server.context_invalid", "rift.mcp.parameter_invalid"] {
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

    fn symbol_failure_requests(
        id: &rift_protocol::read::SymbolAddress,
    ) -> TestResult<[(serde_json::Value, &'static str); 2]> {
        let mut package = symbol_request(id)?;
        package["context"] = json!("staged=true&package=pkg:cargo/serde@1.0.228");
        let mut limit = symbol_request(id)?;
        limit["max_results"] = json!(false);
        Ok([(package, "invalid_request"), (limit, "invalid_request")])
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

        let document = "[source]\ndirectory_depth = 1\n\
                        [search.lexical]\nmax_content = \"2kb\"\n";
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

        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("one/two"))?;
        fs::write(
            directory.path().join("one/two/beacon.rs"),
            "pub fn beacon() {}\n",
        )?;
        let mut configuration = crate::validation::ConfigurationState::accept(directory.path());
        configuration.accepted = Ok(accepted.configuration().clone());
        let limits = configuration.index_limits(WorkspaceIndexLimits::default())?;
        let visibility = rift_core::SourceVisibility::default();
        let text = rift_core::TextFileInclusion::default();
        let refused =
            rift_index::WorkspaceIndex::build(directory.path(), limits, &visibility, &text)
                .expect_err("directory beyond configured depth");
        assert_eq!(refused.slug(), errors::index::workspace_too_deep::SLUG);

        let environment = ConfigurationEnvironment::from_variables([
            ("RIFT_SOURCE_DIRECTORY_DEPTH", "2"),
            ("RIFT_SEARCH_LEXICAL_MAX_CONTENT", "8kb"),
        ]);
        let accepted =
            accept_configuration::<WorkspaceConfiguration>(Some(document), &environment)?;
        accepted
            .configuration()
            .validate()
            .expect("validated collection configuration");
        let lexical = super::lexical_index_limits(&accepted.configuration().search);
        assert_eq!(lexical.unit_bytes_max(), 8 << 10);
        let before = configuration.clone();
        configuration.accepted = Ok(accepted.configuration().clone());
        assert_ne!(
            before.index_configuration(),
            configuration.index_configuration()
        );
        let limits = configuration.index_limits(WorkspaceIndexLimits::default())?;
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
    async fn test_search_keeps_every_matching_declaration() -> TestResult {
        let directory = tempfile::tempdir()?;
        for index in 0..3 {
            fs::write(
                directory.path().join(format!("beacon_{index}.rs")),
                "pub fn beacon() {}\n",
            )?;
        }
        super::hermetic_workspace(directory.path(), "[search]\n")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let answer = search_after_population(&server, "beacon").await?;
        assert_eq!(answer.results.len(), 6);
        let symbols = answer
            .results
            .iter()
            .filter(|hit| {
                matches!(
                    hit.hit,
                    rift_protocol::search::SearchHitTarget::Symbol { .. }
                )
            })
            .count();
        assert_eq!(symbols, 3);
        let paths = answer
            .results
            .iter()
            .filter_map(|hit| hit.path.as_ref())
            .map(|path| path.0.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            paths,
            std::collections::BTreeSet::from(["beacon_0.rs", "beacon_1.rs", "beacon_2.rs"])
        );
        Ok(())
    }

    #[test]
    fn test_collection_environment_outside_supported_bounds_names_the_field() -> TestResult {
        use rift_core::acceptance::{ConfigurationEnvironment, accept_configuration};
        use rift_protocol::configuration::{ConfigurationViolation, WorkspaceConfiguration};

        for (variable, value, field) in [
            ("RIFT_SOURCE_DIRECTORY_DEPTH", "0", "source.directory_depth"),
            (
                "RIFT_SEARCH_LEXICAL_MAX_CONTENT",
                "1b",
                "search.lexical.max_content",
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
            file_rows: None,
            history: None,
        }
    }

    #[test]
    fn a_settled_store_holding_another_tree_asks_the_request_to_recapture() {
        assert!(
            super::ranking_of(
                RevisionScoped::OtherRevision("aaaaaaaa".to_owned()),
                shipped_weights()
            )
            .is_none(),
            "rows from another tree are never merged into this answer, and no warning \
             stands in for the recapture"
        );
    }

    #[test]
    fn a_matched_store_ranks_its_units_under_the_configured_shares() -> TestResult {
        let ranking = super::ranking_of(RevisionScoped::Matched(phased()), shipped_weights())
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

    /// A search handed a publication its store holds no rows for compares the tree itself
    /// before the next attempt, and answers from the publication of that comparison.
    #[tokio::test]
    async fn a_search_retried_over_a_compared_publication_compares_the_tree_itself() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        search_after_population(server, "beacon").await?;
        let other = tempfile::tempdir()?;
        fs::write(other.path().join("lib.rs"), "pub fn lantern() {}\n")?;
        let compared =
            super::ResolvedWorkspace::current(stable_candidate(other.path(), 0)?, Duration::ZERO);
        let comparisons = count_comparisons(server, directory.path());
        let params: SearchParams =
            serde_json::from_value(json!({"query": "beacon", "scope": "local"}))?;

        let (resolved, ..) = server
            .current_search_inputs(&params, Some(&compared))
            .await?;

        assert_eq!(comparisons.load(Ordering::SeqCst), 1);
        assert_eq!(
            resolved.published.reads.tree_revision(),
            server.published.read().await.current.reads.tree_revision(),
            "the retry reads the publication it compared, not the one it was handed"
        );
        Ok(())
    }

    /// The background gives way while a request compares the tree, and not after it.
    #[tokio::test]
    async fn a_comparison_of_the_tree_is_urgent_while_it_runs() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let urgent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (seen, gate) = (Arc::clone(&urgent), server.lanes.gate.clone());
        let root = directory.path().to_path_buf();
        server.force_capture(move |current| {
            seen.store(gate.is_urgent(), Ordering::SeqCst);
            captured_tree(&root, current)
        });
        let published = current_publication(server).await;
        assert!(!server.lanes.gate.is_urgent());

        assert!(server.tree_matches(&resolved_tree(&published)).await?);

        assert!(urgent.load(Ordering::SeqCst));
        assert!(!server.lanes.gate.is_urgent());
        Ok(())
    }

    /// Counts the comparisons of the tree with a publication the requests to `server` make
    /// from here on.
    fn count_comparisons(
        server: &RiftMcp,
        root: &std::path::Path,
    ) -> Arc<std::sync::atomic::AtomicUsize> {
        let comparisons = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&comparisons);
        let root = root.to_path_buf();
        server.force_capture(move |current| {
            counted.fetch_add(1, Ordering::SeqCst);
            captured_tree(&root, current)
        });
        comparisons
    }

    /// How many rows `query` answers, or `None` when it answers that no result is available.
    async fn query_rows(server: &RiftMcp, query: &str) -> TestResult<Option<usize>> {
        use rift_protocol::query::{QueryAnswer, QueryParams, QueryReadResult};

        let output = server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: query.to_owned(),
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0;
        match output.result {
            QueryReadResult::Unavailable(_) => Ok(None),
            QueryReadResult::Results(result) => match result.answer {
                QueryAnswer::Bindings { bindings, .. } => Ok(Some(bindings.len())),
                other => Err(format!("expected bindings, received {other:?}").into()),
            },
        }
    }

    /// The query for the files that hold `text`.
    fn files_holding(text: &str) -> String {
        format!(
            "SELECT ?path {{ SERVICE :search {{ ?hit :pattern '{text}'; :scope 'local'; \
             :target 'file'; :path ?path }} }}"
        )
    }

    /// A query compares the tree once before its searches and once after them, however many
    /// searches it holds.
    #[tokio::test]
    async fn the_searches_of_a_query_read_the_publication_it_compared() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let one = files_holding("beacon");
        let two = "SELECT ?path { \
             SERVICE :search { ?one :pattern 'beacon'; :scope 'local'; :target 'file'; \
             :path ?path } \
             SERVICE :search { ?two :pattern 'pub'; :scope 'local'; :target 'file'; \
             :path ?path } }";
        // A text search waits for the search rows, so the counted queries wait for nothing.
        search_after_population(server, "beacon").await?;
        for query in [one.as_str(), two] {
            let comparisons = count_comparisons(server, directory.path());
            assert_eq!(query_rows(server, query).await?, Some(1));
            assert_eq!(comparisons.load(Ordering::SeqCst), 2, "{query}");
        }
        Ok(())
    }

    /// An unsupervised server over `lib.rs`, whose lexical lane runs over a [`StoreDouble`]
    /// holding every write at its gate. Returns once the first write is held.
    async fn unsupervised_over_gated_store()
    -> TestResult<(tempfile::TempDir, UnsupervisedServer, Arc<StoreDouble>)> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        super::hermetic_workspace(directory.path(), "")?;
        let double = StoreDouble::new();
        let gate = Arc::clone(&double);
        let super::AssembledServer {
            server,
            watcher: _,
            invalidations,
            context,
            history_fill: _,
        } = RiftMcp::assemble_settled(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            unwatched,
            move |index, collection, cancellation, analyzer_revision| {
                gate.attach(index);
                LexicalLane::spawn_over(
                    gate,
                    crate::validation::lexical_double::UNBOUNDED,
                    collection,
                    cancellation,
                    analyzer_revision,
                )
            },
            None,
        )
        .await?;
        // The clear of the empty store, then the first write, which the gate holds.
        double.calls_within_bound(2).await?;
        // A context that is published later would be another publication.
        server.known_dependency_context().await;
        let assembled = UnsupervisedServer {
            server,
            context,
            _invalidations: invalidations,
        };
        Ok((directory, assembled, double))
    }

    /// The query for the symbols the words `text` find.
    fn symbols_found_by(text: &str) -> String {
        format!(
            "SELECT ?symbol {{ SERVICE :search {{ ?hit :query '{text}'; :scope 'local'; \
             :target 'symbol'; :symbol ?symbol }} }}"
        )
    }

    /// A query that waits for the search rows compares the tree once before that wait and once
    /// after its searches, and not again when the rows land.
    #[tokio::test]
    async fn a_query_waiting_for_the_search_rows_keeps_the_tree_it_compared() -> TestResult {
        let (directory, assembled, double) = Box::pin(unsupervised_over_gated_store()).await?;
        let server = &assembled.server;
        let comparisons = count_comparisons(server, directory.path());
        let query = symbols_found_by("beacon");
        let mut read = Box::pin(query_rows(server, &query));
        waits_after(
            read.as_mut(),
            || comparisons.load(Ordering::SeqCst) >= 1,
            "the query answered before its search rows",
        )
        .await;

        double.release_one();

        assert!(matches!(read.await?, Some(1..)));
        assert_eq!(comparisons.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_pinned_package_publication_waits_for_its_search_rows() -> TestResult {
        use super::{StoreRead, wire};

        let (_directory, assembled, double) = Box::pin(unsupervised_over_gated_store()).await?;
        let server = &assembled.server;
        let deadline = server.request_deadline().await;
        let mut selected = server
            .published_for_answer(wire::ErrorPhase::Read, deadline, StoreRead::Unread)
            .await?;
        assert!(!server.stores_ready(&mut selected, StoreRead::Rows).await);
        let ended = super::CancellationToken::new();
        ended.cancel();
        let cancelled = server.pinned_publication(selected.clone(), StoreRead::Rows, deadline);
        assert!(matches!(
            crate::blocking::answering(ended, cancelled).await,
            Err(super::ToolFailure::Registered(failure, _))
                if failure.registered().slug() == errors::server::read_cancelled::SLUG
        ));
        let expected = Arc::clone(&selected.published);
        let mut read = Box::pin(server.pinned_publication(selected, StoreRead::Rows, deadline));
        std::future::poll_fn(|context| {
            assert!(
                read.as_mut().poll(context).is_pending(),
                "rows are held at the store gate"
            );
            std::task::Poll::Ready(())
        })
        .await;
        double.release_one();
        let mut selected = read.await?;
        assert!(Arc::ptr_eq(&selected.published, &expected));
        assert!(server.stores_ready(&mut selected, StoreRead::Rows).await);
        Ok(())
    }

    /// A word search of the project reads the publication its query compared. One that can ask
    /// the global index compares the tree itself before it asks.
    #[tokio::test]
    async fn a_word_search_of_the_project_reads_the_publication_its_query_compared() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        // A context that is published later would be another publication.
        server.known_dependency_context().await;
        search_after_population(server, "beacon").await?;
        let local = symbols_found_by("beacon");
        let all = local.replace("'local'", "'all'");
        for (query, expected) in [(local, 2), (all, 3)] {
            let comparisons = count_comparisons(server, directory.path());
            assert!(matches!(query_rows(server, &query).await?, Some(1..)));
            assert_eq!(comparisons.load(Ordering::SeqCst), expected, "{query}");
        }
        Ok(())
    }

    /// A late report of what the index already holds publishes that index once more. A query
    /// that waits for the search rows meanwhile compares the tree no further time for it.
    #[tokio::test]
    async fn a_repeated_publication_of_one_index_keeps_the_tree_a_query_compared() -> TestResult {
        let (directory, assembled, double) = Box::pin(unsupervised_over_gated_store()).await?;
        let server = &assembled.server;
        let comparisons = count_comparisons(server, directory.path());
        let query = symbols_found_by("beacon");
        let mut read = Box::pin(query_rows(server, &query));
        waits_after(
            read.as_mut(),
            || comparisons.load(Ordering::SeqCst) >= 1,
            "the query answered before its search rows",
        )
        .await;

        let repeat = Box::pin(async {
            let before = Arc::clone(&server.published.read().await.current);
            server
                .validation
                .observe_paths([CoreProjectPath::new("lib.rs")?])?;
            let outcome = rebuild_workspace(
                &assembled.context,
                server.validation.take_pending(),
                workspace_capture(),
            )
            .await?;
            assert_eq!(outcome, RebuildOutcome::Unchanged);
            let after = Arc::clone(&server.published.read().await.current);
            assert!(!Arc::ptr_eq(&before, &after));
            assert!(Arc::ptr_eq(&before.reads, &after.reads));
            double.release_one();
            Ok::<_, Box<dyn Error>>(())
        });

        let (rows, ()) = tokio::try_join!(read, repeat)?;
        assert!(matches!(rows, Some(1..)));
        assert_eq!(comparisons.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// An observed change ends what a waiting query knew: the next wake-up compares the tree.
    #[tokio::test]
    async fn a_change_observed_while_a_query_waits_makes_it_compare_the_tree_again() -> TestResult {
        let (directory, assembled, double) = Box::pin(unsupervised_over_gated_store()).await?;
        let server = &assembled.server;
        let comparisons = count_comparisons(server, directory.path());
        let query = symbols_found_by("beacon");
        let mut read = Box::pin(query_rows(server, &query));
        waits_after(
            read.as_mut(),
            || comparisons.load(Ordering::SeqCst) >= 1,
            "the query answered before its search rows",
        )
        .await;

        server
            .validation
            .observe_paths([CoreProjectPath::new("lib.rs")?])?;
        server.validation.changed.notify_waiters();
        waits_after(
            read.as_mut(),
            || comparisons.load(Ordering::SeqCst) >= 2,
            "the query answered before its search rows",
        )
        .await;

        double.release_one();
        assert!(matches!(read.await?, Some(1..)));
        Ok(())
    }

    /// An edit nothing reported while a query waited for the search rows is found by a
    /// comparison after that wait, so the query answers for the edited tree.
    #[tokio::test]
    async fn an_unreported_edit_while_a_query_waits_reaches_its_answer() -> TestResult {
        let (directory, assembled, double) = Box::pin(unsupervised_over_gated_store()).await?;
        let server = &assembled.server;
        let comparisons = count_comparisons(server, directory.path());
        let observed = server.validation.observed_epoch();
        let query = symbols_found_by("lantern");
        let mut read = Box::pin(query_rows(server, &query));
        waits_after(
            read.as_mut(),
            || comparisons.load(Ordering::SeqCst) >= 1,
            "the query answered before its search rows",
        )
        .await;

        fs::write(directory.path().join("lib.rs"), "pub fn lantern() {}\n")?;
        double.release_one();
        let rebuild = Box::pin(async {
            for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
                if server.validation.observed_epoch() > observed {
                    let outcome = rebuild_workspace(
                        &assembled.context,
                        server.validation.take_pending(),
                        workspace_capture(),
                    )
                    .await?;
                    assert_eq!(outcome, RebuildOutcome::Published);
                    double.release_one();
                    return Ok::<_, Box<dyn Error>>(());
                }
                tokio::time::sleep(SEARCH_TIER_POLL).await;
            }
            Err("the query never asked for the rebuild of the edited file".into())
        });

        let (rows, ()) = tokio::try_join!(read, rebuild)?;
        assert!(
            matches!(rows, Some(1..)),
            "the edited tree answers: {rows:?}"
        );
        Ok(())
    }

    /// A graph query holds the only place there is. A search that lists its hits answers all
    /// the same, and one that joins them with the graph waits for the place.
    #[tokio::test]
    async fn a_search_that_lists_its_hits_takes_no_place_of_a_graph_query() -> TestResult {
        let (_directory, mut assembled) = unsupervised_fixture().await?;
        search_after_population(&assembled.server, "beacon").await?;
        assembled.server.lanes = super::WorkerLanes::isolated(2);
        let server = &assembled.server;
        let joined = "SELECT ?target { SERVICE :search { ?hit :query 'beacon'; :scope 'local'; \
             :target 'symbol'; :symbol ?symbol } ?symbol :calls ?target }";
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let lanes = server.lanes.clone();
        let holder = tokio::spawn(async move {
            lanes
                .run_graph_query("held query", move |_| {
                    let _ = started.send(());
                    let _ = held.recv();
                    Ok(())
                })
                .await
        });
        ready.await?;

        assert_eq!(query_rows(server, &files_holding("beacon")).await?, Some(1));

        let deadline = RequestDeadline::starting(Duration::from_millis(200));
        let refused = query_failure(server, joined, deadline).await?;
        assert_eq!(refused.slug(), errors::server::read_unavailable::SLUG);
        assert!(refused.to_string().contains("graph query"), "{refused}");

        release.send(())?;
        holder.await??;
        Ok(())
    }

    /// Counts how often a search asks whether its caller still waits, and holds it at the first
    /// time: that one reports itself and waits for the release.
    struct HeldSearch {
        ready: tokio::sync::oneshot::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
        asked: Arc<std::sync::atomic::AtomicUsize>,
        asks: Arc<dyn Fn() + Send + Sync>,
    }

    fn held_search() -> HeldSearch {
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let first = std::sync::Mutex::new(Some((started, held)));
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let asks = move || {
            count.fetch_add(1, Ordering::SeqCst);
            let first = first.lock().expect("no ask panics").take();
            if let Some((started, held)) = first {
                let _ = started.send(());
                while matches!(held.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                    rayon::yield_now();
                    std::thread::yield_now();
                }
            }
        };
        HeldSearch {
            ready,
            release,
            asked,
            asks: Arc::new(asks),
        }
    }

    /// Selects every method of [`crowded_server`].
    const CROWD: &str = "SELECT ?hit { SERVICE :search { ?hit :query 'beacon'; :scope 'local'; \
         :target 'symbol' } }";

    /// A server with one read worker, and so with one place for graph queries, over more
    /// methods of one name than a query lists as a short step.
    async fn crowded_server() -> TestResult<(tempfile::TempDir, RiftMcp)> {
        use std::fmt::Write as _;

        let mut source = "export function lantern() {}\n".to_owned();
        for class in 0..=rift_protocol::query::QUERY_MAX_RESULTS {
            writeln!(source, "export class Harbor{class} {{ beacon() {{}} }}")?;
        }
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        super::hermetic_workspace(&root, "[server]\ntimeouts.index = \"30s\"\n")?;
        fs::write(root.join("index.ts"), source)?;
        rift_history::fixture::commit_all(&root, "seed");
        let mut server = RiftMcp::build_settled(&root, WorkspaceIndexLimits::default()).await?;
        search_after_population(&server, "lantern").await?;
        server.lanes = super::WorkerLanes::isolated(1);
        Ok((directory, server))
    }

    /// A search with many hits is held while it builds them, in the only place there is. The
    /// reads answer meanwhile with the only read worker. Released, the query takes the place
    /// again for its graph, so it never waits for the place its own search holds.
    #[tokio::test]
    async fn reads_answer_while_a_large_search_builds_its_hits() -> TestResult {
        let (_directory, server) = crowded_server().await?;
        let HeldSearch {
            ready,
            release,
            asks,
            ..
        } = held_search();
        let search = super::candidates::SEARCH_ASKS.scope(asks, query_rows(&server, CROWD));
        let reads = async {
            ready.await?;
            let symbols = serde_json::from_value(
                json!({"symbol": "rift://symbol/typescript/index#lantern"}),
            )?;
            let sources = serde_json::from_value(
                json!({"source": "rift://source?namespace=local&path=index.ts"}),
            )?;
            let change = serde_json::from_value(json!({"from": "revision=HEAD"}))?;
            server
                .symbols(Parameters(symbols), rmcp::model::Extensions::new())
                .await?;
            server.sources(Parameters(sources)).await?;
            server.change(Parameters(change)).await?;
            release.send(())?;
            Ok::<_, Box<dyn Error>>(())
        };
        let (rows, ()) = tokio::try_join!(Box::pin(search), Box::pin(reads))?;
        assert!(matches!(rows, Some(1..)), "the search answers: {rows:?}");
        Ok(())
    }

    /// The caller of a search goes away while the search builds its hits. The search doesn't
    /// ask a second time, and its place serves the next graph query.
    #[tokio::test]
    async fn a_large_search_nobody_waits_for_frees_its_place() -> TestResult {
        let (_directory, server) = crowded_server().await?;
        let HeldSearch {
            ready,
            release,
            asked,
            asks,
        } = held_search();
        let search = super::candidates::SEARCH_ASKS.scope(asks, query_rows(&server, CROWD));
        tokio::select! {
            biased;
            ended = Box::pin(search) => {
                return Err(format!("the search is held until its release: {ended:?}").into());
            }
            started = ready => started?,
        }
        release.send(())?;

        let next = server.lanes.run_graph_query("next query", |_| Ok(()));
        tokio::time::timeout(Duration::from_secs(30), next).await??;
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        Ok(())
    }

    /// The comparison itself is the barrier: the edit lands right after the one before the
    /// search, or right before the one after it. Either way the query starts over, and answers
    /// from the text after the edit.
    #[tokio::test]
    async fn a_query_whose_tree_moves_around_its_search_reads_the_new_text() -> TestResult {
        for edited_before_search in [true, false] {
            let (directory, server) = fixture().await?;
            let beacon = files_holding("beacon");
            search_after_population(&server, "beacon").await?;
            assert_eq!(query_rows(&server, &beacon).await?, Some(1));
            let rounds = std::sync::atomic::AtomicUsize::new(0);
            let root = directory.path().to_path_buf();
            server.force_capture(move |current| {
                let edit = || {
                    fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")
                        .expect("the fixture write must land");
                };
                let round = rounds.fetch_add(1, Ordering::SeqCst);
                if round == 1 && !edited_before_search {
                    edit();
                }
                let compared = captured_tree(&root, current);
                if round == 0 && edited_before_search {
                    edit();
                }
                compared
            });

            assert_eq!(
                query_rows(&server, &files_holding("lantern")).await?,
                Some(1),
                "edited before the search: {edited_before_search}"
            );
            assert_eq!(query_rows(&server, &beacon).await?, Some(0));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_moved_package_service_selects_a_new_publication() -> TestResult {
        let (directory, server) = fixture().await?;
        let root = directory.path().to_path_buf();
        let rounds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compared = Arc::clone(&rounds);
        server.force_capture(move |current| {
            let round = compared.fetch_add(1, Ordering::SeqCst);
            assert!(
                round < 20,
                "a package attempt must leave the replaced publication"
            );
            let capture = captured_tree(&root, current);
            if round == 1 {
                fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")
                    .expect("edited declaration");
            }
            capture
        });
        let query = "SELECT ?id { SERVICE :search { ?hit :pattern 'lantern'; :scope 'local'; :target 'symbol'; :context 'worktree=.&package=pkg:cargo/demo@1.0.0'; :symbol ?id } }";
        assert_eq!(query_rows(&server, query).await?, Some(1));
        assert!(rounds.load(Ordering::SeqCst) >= 3);
        Ok(())
    }

    /// The registered error `query` ends in under `deadline`.
    async fn query_failure(
        server: &RiftMcp,
        query: &str,
        deadline: RequestDeadline,
    ) -> TestResult<rift_error::RiftError> {
        let params = rift_protocol::query::QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: query.to_owned(),
            ..Default::default()
        };
        match super::LIST_DEADLINE
            .scope(deadline, server.graph_query(params))
            .await
        {
            Err(crate::output::ToolFailure::Registered(failure, _)) => {
                Ok(failure.registered().clone())
            }
            Err(failure) => Err(format!("{failure:?}").into()),
            Ok(_) => Err(format!("{query} must fail").into()),
        }
    }

    /// A tree that moves under a query until its deadline ends the query as temporarily
    /// unavailable. The comparison after the search holds the query until the deadline is
    /// over, so no attempt follows it.
    #[tokio::test]
    async fn a_query_whose_tree_moves_until_its_deadline_is_unavailable() -> TestResult {
        let (directory, assembled) = unsupervised_fixture().await?;
        let server = &assembled.server;
        let beacon = files_holding("beacon");
        search_after_population(server, "beacon").await?;
        assert_eq!(query_rows(server, &beacon).await?, Some(1));
        let deadline = RequestDeadline::starting(Duration::from_secs(3));
        let rounds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&rounds);
        let root = directory.path().to_path_buf();
        server.force_capture(move |current| {
            if counted.fetch_add(1, Ordering::SeqCst) == 1 {
                fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")
                    .expect("the fixture write must land");
                while !deadline.is_spent() {
                    std::thread::sleep(deadline.remaining());
                }
            }
            captured_tree(&root, current)
        });

        let failure = query_failure(server, &beacon, deadline).await?;

        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        assert!(failure.to_string().contains("kept changing"), "{failure}");
        assert_eq!(rounds.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// A comparison that fails after a search or an edge walk ends the query with its own
    /// error, and no attempt follows it.
    #[tokio::test]
    async fn a_query_whose_comparison_fails_reports_that_failure() -> TestResult {
        let (directory, server) = engine_server().await?;
        let caller = captured_traversal_seed(&current_publication(&server).await.reads, "caller")?;
        search_after_population(&server, "caller").await?;
        for query in [
            files_holding("caller"),
            format!("SELECT ?callee {{ <{caller}> :calls ?callee }}"),
            "SELECT ?caller ?callee { ?caller :calls ?callee }".to_owned(),
        ] {
            let rounds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = Arc::clone(&rounds);
            let root = directory.path().to_path_buf();
            server.force_capture(move |current| {
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    return captured_tree(&root, current);
                }
                errors::index::workspace_too_many_files()
                    .path(root.join("main.py"))
                    .field("source.files")
                    .observed(2_usize)
                    .maximum(1_usize)
                    .fail()
            });

            let deadline = RequestDeadline::starting(Duration::from_secs(30));
            let failure = query_failure(&server, &query, deadline).await?;

            assert_eq!(
                failure.slug(),
                errors::index::workspace_too_many_files::SLUG,
                "{query}: {failure}"
            );
            assert_eq!(rounds.load(Ordering::SeqCst), 2, "{query}");
        }
        server.engine_pool().await.shutdown().await;
        Ok(())
    }

    /// The file of the queried symbol moves right after the comparison of the tree, before the
    /// query reads its source from the disk: the publication takes the file from the index it
    /// lies over. The query starts over, and answers from the new text.
    #[tokio::test]
    async fn a_query_whose_source_moves_under_its_read_starts_over() -> TestResult {
        use rift_protocol::query::{QueryAnswer, QueryParams, QueryReadResult};

        let (directory, server, id) = canonical_fixture().await?;
        let root = directory.path().to_path_buf();
        fs::write(root.join("other.rs"), "pub fn other() {}\n")?;
        assert!(!search_symbols(&server, "other").await?.results.is_empty());
        assert!(
            current_publication(&server)
                .await
                .reads
                .workspace_index()
                .takes_from_base(&rift_core::ProjectPath::new("lib.rs")?),
            "the publication reads the file from the index it lies over"
        );
        let edited = std::sync::atomic::AtomicBool::new(false);
        server.force_capture(move |current| {
            let compared = captured_tree(&root, current);
            if !edited.swap(true, Ordering::SeqCst) {
                fs::write(root.join("lib.rs"), "pub fn beacon() {\n    // moved\n}\n")
                    .expect("the fixture write must land");
            }
            compared
        });

        let output = server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: format!(
                    "SELECT ?source {{ ?element :of <{}>; :index 0; :source ?source }}",
                    id.as_str()
                ),
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0;

        let QueryReadResult::Results(result) = output.result else {
            return Err(format!("{:?}", output.result).into());
        };
        let QueryAnswer::Bindings { bindings, .. } = &result.answer else {
            return Err("expected bindings".into());
        };
        let rows = serde_json::to_string(bindings)?;
        assert!(rows.contains("// moved"), "{rows}");
        Ok(())
    }

    /// `query` at the commit `HEAD` names.
    fn query_at_head(query: &str) -> TestResult<rift_protocol::query::QueryParams> {
        Ok(rift_protocol::query::QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            revision: Some(rift_protocol::revision::Revision::parse("HEAD")?),
            query: query.to_owned(),
            ..Default::default()
        })
    }

    /// The rows and the warnings `query` answers at the commit `HEAD` names.
    async fn answer_at_head(
        server: &RiftMcp,
        query: &str,
    ) -> TestResult<(serde_json::Value, String)> {
        use rift_protocol::query::{QueryAnswer, QueryReadResult};

        let output = server
            .graph_query(query_at_head(query)?)
            .await
            .map_err(|failure| format!("{query}: {failure:?}"))?
            .0;
        let QueryReadResult::Results(result) = output.result else {
            return Err(format!("{query}: {:?}", output.result).into());
        };
        let QueryAnswer::Bindings { bindings, .. } = &result.answer else {
            return Err(format!("{query}: expected bindings").into());
        };
        Ok((
            serde_json::to_value(bindings)?,
            serde_json::to_string(&result.warnings)?,
        ))
    }

    /// An edge walk at a commit answers the edges of that commit, in the main worktree and in
    /// a linked one: with the files as committed, with the call removed, and with it back. The
    /// language engine of the worktree reads its files, and has no part in the answer.
    #[tokio::test]
    async fn an_edge_walk_at_a_commit_reads_the_edges_of_that_commit() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let (main, linked) = (root.join("main"), root.join("linked"));
        fs::create_dir(&main)?;
        rift_history::fixture::init(&main);
        fs::write(
            main.join("service.py"),
            "def serve(port: int) -> int:\n    return port\n",
        )?;
        fs::write(main.join("main.py"), main_module(1))?;
        captured_python_traversal_metadata(&main)?;
        super::hermetic_workspace(&main, "[languages.python.lsp]\nembedded = 'ty'\n")?;
        rift_history::fixture::commit_all(&main, "call serve");
        let linked_path = linked.to_str().ok_or("temporary path is UTF-8")?;
        rift_history::fixture::git(
            &main,
            &["worktree", "add", "-q", "--detach", linked_path, "HEAD"],
        );
        for worktree in [&main, &linked] {
            let server = RiftMcp::build_settled(worktree, WorkspaceIndexLimits::default()).await?;
            let reads = Arc::clone(&current_publication(&server).await.reads);
            let caller = captured_traversal_seed(&reads, "caller")?;
            let serve = captured_traversal_seed(&reads, "serve")?;
            let seeded = format!("SELECT ?callee {{ <{caller}> :calls ?callee }}");
            let incoming = format!("SELECT ?caller {{ ?caller :calls <{serve}> }}");
            let every = "SELECT ?caller ?callee { ?caller :calls ?callee }".to_owned();
            for edit in [None, Some(2), Some(3)] {
                if let Some(edit) = edit {
                    fs::write(worktree.join("main.py"), main_module(edit))?;
                    assert_eq!(
                        query_rows(&server, &seeded).await?.map(|rows| rows > 0),
                        Some(edit % 2 == 1),
                        "the working tree after edit {edit}"
                    );
                }
                for (query, reached) in [
                    (&seeded, [&serve, &serve]),
                    (&incoming, [&caller, &caller]),
                    (&every, [&caller, &serve]),
                ] {
                    let (rows, _warnings) = answer_at_head(&server, query).await?;
                    assert_eq!(
                        rows.as_array().map(Vec::len),
                        Some(1),
                        "{query}, edit {edit:?}: {rows}"
                    );
                    for symbol in reached {
                        assert!(
                            rows.to_string().contains(symbol),
                            "{query}, edit {edit:?}: {rows}"
                        );
                    }
                }
                if edit.is_none() {
                    assert!(
                        !server.engine_pool().await.runs_an_engine(),
                        "commit reads use no working-tree engine"
                    );
                    server.start_fixture_python().await?;
                }
            }
            server.engine_pool().await.shutdown().await;
        }
        Ok(())
    }

    /// A commit holds the edges of the project alone. A walk over calls that reaches the
    /// standard library ends there and says so; a step or a source only the library holds is
    /// refused by its name.
    async fn commit_walk_into_the_standard_library(configuration: &str) -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(root.join("service.py"), "")?;
        fs::write(
            root.join("main.py"),
            "import json\n\n\ndef caller():\n    return json.dumps(1)\n\n\n\
             def entry():\n    return caller()\n",
        )?;
        captured_python_traversal_metadata(root)?;
        super::hermetic_workspace(root, configuration)?;
        rift_history::fixture::commit_all(root, "print as JSON");
        let server = RiftMcp::build_settled(root, WorkspaceIndexLimits::default()).await?;
        let reads = Arc::clone(&current_publication(&server).await.reads);
        let entry = captured_traversal_seed(&reads, "entry")?;
        let caller = captured_traversal_seed(&reads, "caller")?;
        fs::write(root.join("main.py"), main_module(2))?;

        let calls = format!("SELECT ?callee {{ <{entry}> :calls+ ?callee }}");
        let (rows, warnings) = answer_at_head(&server, &calls).await?;
        for callee in [caller.as_str(), "rift://symbol/python/json#dumps"] {
            assert!(rows.to_string().contains(callee), "{rows}");
        }
        assert!(warnings.contains("at a commit"), "{warnings}");

        for (query, named) in [
            (
                format!("SELECT ?target {{ <{entry}> :references+ ?target }}"),
                "edges of dependencies and standard libraries at a commit",
            ),
            (
                format!(
                    "SELECT ?source {{ <{caller}> :calls ?target . \
                     ?element :of ?target; :index 0; :source ?source }}"
                ),
                "syntax elements of dependencies and standard libraries at a commit",
            ),
        ] {
            let failure = match server.graph_query(query_at_head(&query)?).await {
                Err(crate::output::ToolFailure::Registered(failure, _)) => {
                    failure.registered().clone()
                }
                Err(failure) => return Err(format!("{query}: {failure:?}").into()),
                Ok(answer) => return Err(format!("{query}: {:?}", answer.0.result).into()),
            };
            assert_eq!(failure.slug(), errors::server::read_unsupported::SLUG);
            assert!(failure.to_string().contains(named), "{query}: {failure}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_edge_walk_at_a_commit_names_what_it_does_not_hold() -> TestResult {
        Box::pin(commit_walk_into_the_standard_library("")).await
    }

    #[tokio::test]
    async fn an_edge_walk_at_a_commit_names_it_with_the_global_index_off() -> TestResult {
        Box::pin(commit_walk_into_the_standard_library(
            "[global]\nenabled = false\n",
        ))
        .await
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

    async fn search_after_population(server: &RiftMcp, query: &str) -> TestResult<SearchResult> {
        Ok(run_search(server, query).await?)
    }

    async fn search_at_limit_after_population(
        server: &RiftMcp,
        query: &str,
        limit: u64,
    ) -> TestResult<SearchResult> {
        let params: SearchParams =
            serde_json::from_value(json!({"query": query, "max_results": limit}))
                .expect("test search parameters must deserialize");
        Ok(server.answered_search(Parameters(params)).await?.0)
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

    /// Lexical matches retain their complete ordered identities across response pages.
    #[tokio::test]
    async fn search_keeps_every_lexical_match_across_pages() -> TestResult {
        let directory = tempfile::tempdir()?;
        for index in 0..21 {
            fs::write(
                directory.path().join(format!("beacon_{index:02}.rs")),
                "pub fn beacon() {}\n",
            )?;
        }
        super::hermetic_workspace(directory.path(), "")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let mut paths = std::collections::BTreeSet::new();
        let mut request: SearchParams = serde_json::from_value(
            json!({"query": "beacon", "target":"symbol", "max_results": 7}),
        )?;
        for page in 1..=3 {
            request.page = page;
            let answer = server
                .answered_search(Parameters(request.clone()))
                .await
                .map_err(rmcp::ErrorData::from)?
                .0;
            assert_eq!(answer.pagination.pages, 3);
            for hit in answer.results {
                paths.insert(hit.path.ok_or("project path")?);
            }
        }
        assert_eq!(paths.len(), 21);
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
        super::hermetic_workspace(root, "")?;
        let server = RiftMcp::build_settled(root, WorkspaceIndexLimits::default()).await?;
        search_after_population(&server, "beacon").await?;

        let query = |terms: &str, selector: &str, page, revision| {
            server.graph_query(QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
                include: rift_protocol::query::QueryInclude::default(),
                language: QueryLanguage::Sparql,
                page, max_results: 2, revision,
                query: format!(
                    "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
                     SELECT ?hit ?path {{ SERVICE :search {{ ?hit :query '{terms}'; :target 'symbol'; {selector} :path ?path }} }} ORDER BY ?hit"
                ),
            })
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
            let answer = serde_json::to_value(query("beacon", selector, 1, None).await?.0)?;
            let rows = answer["answer"]["bindings"]
                .as_array()
                .ok_or_else(|| format!("complete bindings expected: {answer}"))?;
            assert_eq!(rows.len(), 1, "{answer}");
            assert_eq!(rows[0]["path"]["value"], path, "{answer}");
        }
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
            let mut rows = Vec::new();
            let mut page = 1;
            let mut revision = None;
            loop {
                let output = query(terms, selector, page, revision.clone()).await?.0;
                if let rift_protocol::query::QueryReadResult::Results(result) = &output.result {
                    revision.clone_from(&result.revision);
                }
                let answer = serde_json::to_value(output)?;
                assert_ne!(answer["outcome"], "unavailable", "{answer}");
                let bindings = answer["answer"]["bindings"]
                    .as_array()
                    .ok_or_else(|| format!("bindings expected: {answer}"))?;
                assert!(bindings.len() <= 2, "{answer}");
                rows.extend(bindings.iter().cloned());
                if page == answer["pages"].as_u64().ok_or("page count")? {
                    assert_eq!(rows.len() as u64, answer["total"].as_u64().ok_or("total")?);
                    break;
                }
                page += 1;
            }
            assert!(!rows.is_empty());
            assert!(
                rows.iter()
                    .all(|row| row["path"]["value"].as_str().is_some_and(selected)),
                "{rows:?}"
            );
            if let Some(expected) = rows_expected {
                assert_eq!(rows.len(), expected);
            }
        }
        Ok(())
    }

    /// A search served from a linked worktree names that worktree in its context, and the
    /// printed value passed back as `context` from the main worktree reads the same one.
    #[tokio::test]
    async fn a_linked_worktree_search_prints_a_context_that_reads_it_again() -> TestResult {
        use rift_protocol::context::ReadContext;
        use rift_protocol::query::{QueryReadResult, QueryToolParams};

        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        rift_history::fixture::init(&main);
        fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
        let agent = main.join(".claude/worktrees/agent-a");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/agent",
                agent.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        let agent = agent.canonicalize()?;
        super::hermetic_workspace(&agent, "")?;
        let server = RiftMcp::build_settled(&agent, WorkspaceIndexLimits::default()).await?;
        search_after_population(&server, "amber").await?;

        let output = server
            .search_query(Parameters(QueryToolParams {
                context: Some(ReadContext::parse("context: worktree=agent-a")?),
                include: rift_protocol::query::QueryInclude::default(),
                page: 1,
                max_results: 10,
                query: "SELECT ?symbol { SERVICE :search { ?hit :query 'amber'; :target 'symbol'; :symbol ?symbol } }".to_owned(),
            }))
            .await?
            .0;
        let QueryReadResult::Results(result) = output.result else {
            return Err("the search answers results".into());
        };
        let context = result.context.ok_or("the search names its context")?;
        assert_eq!(context.to_string(), "worktree=agent-a");
        assert_eq!(
            context.worktree,
            rift_history::fixture::printed_folder(&agent)
        );
        assert_eq!(context.branch.as_deref(), Some("feat/agent"));
        let replayed = crate::context::resolve_context(
            &main,
            &ReadContext::parse(&format!("context: {context}"))?,
        )?;
        assert_eq!(replayed.worktree().root(), agent.as_path());
        assert_eq!(replayed.answer(), context);

        // A call through tools/call that names no worktree is refused: two checkouts exist.
        let wired = server.clone();
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            let service = wired
                .serve(server_transport)
                .await
                .expect("server initializes");
            service.waiting().await.expect("server stops")
        });
        let client = ().serve(client_transport).await?;
        let main_folder = rift_history::fixture::printed_folder(&main);
        let agent_folder = rift_history::fixture::printed_folder(&agent);
        let width = main_folder.len().max(agent_folder.len());
        for (tool, unnamed) in [
            ("search", json!({"query": "amber"})),
            (
                "search",
                json!({"query": "amber", "context": "revision=HEAD"}),
            ),
            ("change", json!({})),
            (
                "change",
                json!({"from": "worktree=.", "to": "revision=HEAD"}),
            ),
        ] {
            let refused = client
                .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments(&unnamed)?))
                .await?;
            assert_eq!(refused.is_error, Some(true), "{tool} {unnamed}");
            let text = refused
                .content
                .iter()
                .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
                .collect::<String>();
            assert_eq!(
                text,
                format!(
                    "error - invalid request\n\
                     context is required: this repository has several worktrees. Pass the \
                     context of the worktree whose folder holds your working directory:\n\n\
                     context: worktree=.        | {main_folder:<width$}  | main\n\
                     context: worktree=agent-a  | {agent_folder:<width$}  | feat/agent\n"
                ),
                "{tool} {unnamed}"
            );
        }
        client.cancel().await?;
        serving.await?;
        Ok(())
    }

    /// Every matched row reaches pagination, so a `limit: 1` request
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
            answer.warnings.is_empty(),
            "matching content must answer cleanly: {:?}",
            answer.warnings
        );
        Ok(())
    }
    #[tokio::test]
    async fn test_search_pages_keep_every_collected_match() -> TestResult {
        let directory = tempfile::tempdir()?;
        for index in 0..3 {
            fs::write(
                directory.path().join(format!("beacon_{index}.rs")),
                "pub fn beacon() {}\n",
            )?;
        }
        super::hermetic_workspace(directory.path(), "[search]\n[search.lexical]\n")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let answer = search_after_population(&server, "beacon").await?;
        assert_eq!(answer.results.len(), 6);
        let symbols = answer
            .results
            .iter()
            .filter(|hit| matches!(hit.hit, rift_protocol::read::SearchHitTarget::Symbol { .. }))
            .count();
        assert_eq!(symbols, 3);
        let paths = answer
            .results
            .iter()
            .filter_map(|hit| hit.path.as_ref())
            .map(|path| path.0.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            paths,
            std::collections::BTreeSet::from(["beacon_0.rs", "beacon_1.rs", "beacon_2.rs"])
        );
        Ok(())
    }

    fn prune_stored_commits(
        root: &std::path::Path,
    ) -> TestResult<std::collections::HashMap<String, rift_history_store::HeldCommit>> {
        let configuration = crate::validation::ConfigurationState::accept(root);
        let revision = crate::history::owner_store_revision(
            root,
            &rift_protocol::identity::SymbolNamespace::Local,
            &rift_analysis::analyzer_revision().0,
            &configuration,
        )?;
        let common = rift_history::Repository::open(root)?
            .common_directory()
            .to_path_buf();
        let location = rift_history_store::StoreLocation::repository(&common, &revision);
        Ok(rift_history_store::HistoryStore::open(&location)?
            .reader()
            .connect()?
            .held()?)
    }

    struct PruneFill {
        first: HeldAnalysis,
        _repeated: HeldAnalysis,
    }

    impl PruneFill {
        fn release(&self) {
            self.first.release();
        }
    }

    /// One actual Git server with a fill held before its first commit write.
    async fn prune_fixture(
        hold_repeated: bool,
    ) -> TestResult<(tempfile::TempDir, RiftMcp, PruneFill)> {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        super::hermetic_workspace(
            directory.path(),
            "[global]\nenabled = false\n[providers.history]\nmax_revisions = 1\n",
        )?;
        for value in [1, 2] {
            fs::write(
                directory.path().join("lib.rs"),
                format!("pub fn beacon() {{ let value = {value}; }}\n"),
            )?;
            rift_history::fixture::commit_all(directory.path(), "source");
        }
        let (mut held, first_gate) = HeldAnalysis::new();
        let (repeated, repeated_gate) = HeldAnalysis::new();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let gate: crate::history::AnalysisGate = Arc::new(move || {
            if hold_repeated && calls.fetch_add(1, Ordering::SeqCst) > 0 {
                repeated_gate();
            } else {
                first_gate();
            }
        });
        let assembled = RiftMcp::assemble_settled(
            super::absolute_root(directory.path())?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            crate::validation::unwatched,
            LexicalLane::spawn,
            Some(gate),
        )
        .await?;
        let server = assembled.supervised().await;
        held.reached().await?;
        Ok((
            directory,
            server,
            PruneFill {
                first: held,
                _repeated: repeated,
            },
        ))
    }

    async fn start_prune_job(
        server: &RiftMcp,
    ) -> TestResult<(
        crate::index_prune::ServedPrunes,
        crate::index_prune::PruneStatus,
    )> {
        let jobs = crate::index_prune::ServedPrunes::new(
            server.clone(),
            Arc::new(crate::http::IdleTracker::new()),
        );
        let response = crate::index_prune::start(axum::extract::State(jobs.clone())).await;
        let body = axum::body::to_bytes(response.into_body(), 65536).await?;
        Ok((jobs, serde_json::from_slice(&body)?))
    }

    async fn finished_prune_job(
        jobs: crate::index_prune::ServedPrunes,
        id: u64,
    ) -> TestResult<crate::index_prune::PruneStatus> {
        let read = async {
            loop {
                let response = crate::index_prune::status(
                    axum::extract::State(jobs.clone()),
                    axum::extract::Path(id),
                )
                .await;
                let body = axum::body::to_bytes(response.into_body(), 65536).await?;
                let status: crate::index_prune::PruneStatus = serde_json::from_slice(&body)?;
                if status.state.ended() {
                    return TestResult::Ok(status);
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), read).await?
    }

    async fn queued_prune(server: &RiftMcp) -> TestResult {
        let lane = server.history.as_ref().ok_or("history lane")?;
        tokio::time::timeout(Duration::from_secs(30), async {
            while !lane.prune_is_queued() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok(())
    }

    /// #2080: a fill stores a new HEAD after the request, before the prune's writer turn.
    #[tokio::test]
    async fn a_served_prune_keeps_a_head_stored_while_it_waits() -> TestResult {
        let (directory, server, held) = prune_fixture(true).await?;
        let stop = server.validation.cancellation.clone();
        let _stop = stop.drop_guard();
        let repository = rift_history::Repository::open(directory.path())?;
        let newest = repository.resolve("HEAD")?.commit_id();
        let previous = repository.resolve("HEAD~1")?.commit_id();
        rift_history::fixture::git(directory.path(), &["update-ref", "HEAD", &previous]);
        let (jobs, started) = start_prune_job(&server).await?;
        queued_prune(&server).await?;
        assert_eq!(started.state, rift_protocol::lock::IndexJobState::Running);
        rift_history::fixture::git(directory.path(), &["update-ref", "HEAD", &newest]);
        held.release();
        let status = finished_prune_job(jobs, started.id).await?;
        assert_eq!(
            status.state,
            rift_protocol::lock::IndexJobState::Succeeded,
            "{status:?}"
        );
        assert!(prune_stored_commits(directory.path())?.contains_key(&newest));
        Ok(())
    }

    /// #2080: a loaded linked checkout's commit survives another workspace's prune.
    #[tokio::test]
    async fn a_served_prune_keeps_a_loaded_linked_checkout() -> TestResult {
        let (directory, server, held) = prune_fixture(false).await?;
        let _stop = server.validation.cancellation.clone().drop_guard();
        let parent = tempfile::tempdir()?;
        let linked = parent.path().join("linked");
        rift_history::fixture::git(
            directory.path(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().ok_or("linked path")?,
                "HEAD~1",
            ],
        );
        let loaded = RiftMcp::build_settled(&linked, WorkspaceIndexLimits::default()).await?;
        let _linked_stop = loaded.validation.cancellation.clone().drop_guard();
        let newest = rift_history::Repository::open(&linked)?
            .resolve("HEAD")?
            .commit_id();
        // This scope is already filling main, so the linked lane queues behind it.
        let lane = loaded
            .history
            .as_ref()
            .ok_or("linked history lane")?
            .clone();
        let sync = tokio::spawn(async move { lane.sync(None, false).await });
        queued_prune(&server).await?;
        held.release();
        sync.await??;
        assert!(prune_stored_commits(directory.path())?.contains_key(&newest));
        let (jobs, started) = start_prune_job(&server).await?;
        let status = finished_prune_job(jobs, started.id).await?;
        assert_eq!(
            status.state,
            rift_protocol::lock::IndexJobState::Succeeded,
            "{status:?}"
        );
        assert_eq!(status.result.ok_or("prune result")?.revisions, 0);
        assert!(prune_stored_commits(directory.path())?.contains_key(&newest));
        Ok(())
    }

    /// #2080: a queued prune reports the server stop and retains a failed job.
    #[tokio::test]
    async fn a_stopped_lane_answers_its_queued_prune() -> TestResult {
        let (_directory, server, held) = prune_fixture(false).await?;
        let _stop = server.validation.cancellation.clone().drop_guard();
        let (jobs, started) = start_prune_job(&server).await?;
        queued_prune(&server).await?;
        server.validation.cancellation.cancel();
        held.release();
        let status = finished_prune_job(jobs, started.id).await?;
        assert_eq!(status.state, rift_protocol::lock::IndexJobState::Failed);
        let failure = status.failure.ok_or("failed prune")?;
        assert!(
            failure
                .message
                .contains("the server stopped before the prune ran"),
            "{failure:?}"
        );
        assert_eq!(
            failure.slug,
            errors::server::read_unavailable::SLUG.as_str()
        );
        Ok(())
    }

    /// #2080: a plan failure is retained with its registered slug.
    #[tokio::test]
    async fn a_served_prune_retains_a_plan_failure() -> TestResult {
        let (directory, server, held) = prune_fixture(false).await?;
        let _stop = server.validation.cancellation.clone().drop_guard();
        held.release();
        fs::write(directory.path().join("rift.toml"), "[server\n")?;
        let (jobs, started) = start_prune_job(&server).await?;
        let status = finished_prune_job(jobs, started.id).await?;
        assert_eq!(status.state, rift_protocol::lock::IndexJobState::Failed);
        assert_eq!(
            status.failure.as_ref().map(|failure| failure.slug.as_str()),
            Some(errors::core::configuration_malformed::SLUG.as_str())
        );
        assert!(status.result.is_none());
        Ok(())
    }
}
