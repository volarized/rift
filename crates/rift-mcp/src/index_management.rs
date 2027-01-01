//! Workspace index operations used by the CLI.

pub(crate) mod history;
mod state;
mod worktree_state;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rift_error::{RiftError, errors};
use rift_protocol::configuration::HISTORY_REVISIONS_MAX;
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::lock::IndexCompactStep;
use tokio_util::sync::CancellationToken;

pub use history::PruneRun;
pub(crate) use state::write_counts;
pub use state::{IndexInfo, SharedIndex, WorkspaceIndexInfo, current_info, info, served_info};
pub(crate) use worktree_state::project_root;
pub use worktree_state::{
    MeasuredWorktree, SyncStart, WorktreeEntry, WorktreeRecord, WorktreeState, leaving_worktrees,
    prune_removed_worktrees, record_worktree_synced, set_worktree_activity, set_worktree_state,
    sync_start, unix_millis, worktree_current, worktree_states, write_worktree_record,
};

use crate::{BuildCheckout, WorkspaceStorage};

/// What one index a project serves is: the project itself, a registered project, or a
/// profile of either.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexScope {
    /// The project the command runs in.
    Current,
    /// A project registered in `[projects]`, by registration name.
    Project(String),
    /// A profile of the current project (`project` absent) or of a registered project.
    Profile {
        /// The registered project that declares the profile.
        project: Option<String>,
        /// The profile name.
        profile: String,
    },
}

impl IndexScope {
    /// The registered project this index belongs to.
    #[must_use]
    pub fn project(&self) -> Option<&str> {
        match self {
            Self::Current | Self::Profile { project: None, .. } => None,
            Self::Project(project)
            | Self::Profile {
                project: Some(project),
                ..
            } => Some(project),
        }
    }

    /// The profile this index serves.
    #[must_use]
    pub fn profile(&self) -> Option<&str> {
        match self {
            Self::Profile { profile, .. } => Some(profile),
            Self::Current | Self::Project(_) => None,
        }
    }
}

impl IndexScope {
    /// The served namespace of this index, the one its symbols' FQDNs carry.
    #[must_use]
    pub fn namespace(&self) -> SymbolNamespace {
        match self {
            Self::Current => SymbolNamespace::Local,
            Self::Project(name) => SymbolNamespace::NamedLocal { name: name.clone() },
            Self::Profile {
                project: None,
                profile,
            } => SymbolNamespace::ProfileLocal {
                name: profile.clone(),
            },
            Self::Profile {
                project: Some(project),
                profile,
            } => SymbolNamespace::NamedProfileLocal {
                project: project.clone(),
                name: profile.clone(),
            },
        }
    }
}

impl std::fmt::Display for IndexScope {
    /// The served address: `local`, `local:dev`, `local@oss`, `local@oss:dev`.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.namespace().local_scope() {
            Ok(scope) => formatter.write_str(&scope),
            // Registration accepted every name; a refused one still names itself.
            Err(_) => write!(formatter, "{self:?}"),
        }
    }
}

/// The current project at `root` and every index it serves: its profiles, each registered
/// project, and each registered project's profiles, the set `rift index info` lists and a
/// proxy started at `root` serves.
///
/// # Errors
/// Reports a configuration the proxy refuses.
pub fn served_indexes(
    root: &Path,
    home: Option<&Path>,
) -> Result<Vec<(IndexScope, std::path::PathBuf)>, RiftError> {
    let mut indexes = vec![(IndexScope::Current, root.to_path_buf())];
    indexes.extend(crate::proxy::served_indexes(root, home)?);
    Ok(indexes)
}

/// Checks one `[projects]` entry, a name and its path, of the project at `root` before it is
/// saved. Other entries are not read, so each broken one can be corrected alone.
///
/// # Errors
/// Reports a path that names no folder, or the project's own folder.
pub fn accept_project(
    root: &Path,
    entry: (&str, &str),
    home: Option<&Path>,
) -> Result<(), RiftError> {
    crate::proxy::accept_project(root, entry, home)
}

/// The initialized submodule folders inside `root`.
///
/// # Errors
/// Reports unreadable submodule configuration.
pub fn submodule_paths(root: &Path) -> Result<Vec<std::path::PathBuf>, RiftError> {
    match rift_history::Repository::open(root) {
        Ok(repository) => repository.submodule_paths(),
        Err(error) if rift_history::is_live_only(&error) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// The root of the worktree that `value` selects from `start`.
///
/// # Errors
/// Reports a value the repository holds no worktree for, naming the worktrees it holds.
pub fn worktree_folder(start: &Path, value: &str) -> Result<std::path::PathBuf, RiftError> {
    let context = rift_protocol::context::ReadContext::default()
        .with_worktree(rift_protocol::context::Worktree::parse(value));
    // The worktree is wanted whole, so it needs no folder that matches `start`.
    let start =
        crate::repository::other_than_worktree_root(start).unwrap_or_else(|| start.to_path_buf());
    let resolved = crate::context::resolve_context(&start, &context)?;
    Ok(resolved.worktree().root().to_path_buf())
}

/// The project folder selected in the named checkout.
///
/// # Errors
/// Reports an invalid worktree value, an unknown worktree, or a missing project folder.
pub fn project_worktree_folder(start: &Path, value: &str) -> Result<std::path::PathBuf, RiftError> {
    use rift_protocol::context::{ReadContext, Worktree};
    let context = ReadContext::default().with_worktree(Worktree::parse(value));
    Ok(crate::context::resolve_context(start, &context)?
        .folder()
        .to_path_buf())
}

/// Which persisted rows an index sync refreshes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    /// Build the baseline while reusing unchanged rows and analyzed revisions.
    Initial,
    /// Rebuild the baseline and reanalyze selected revisions.
    Full,
}

impl SyncMode {
    const fn argument(self) -> &'static str {
        match self {
            Self::Initial => "--initial",
            Self::Full => "--full",
        }
    }
}

/// Completion of a stage of the workspace publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexProgress {
    /// Source analysis and the map are ready, holding `symbols` symbols and `edges` edges.
    /// The counts travel with the step so a sync followed from another process shows them
    /// while the rows are written.
    SourcePrepared {
        /// The symbols the prepared publication holds.
        symbols: u64,
        /// The edges the prepared publication holds.
        edges: u64,
    },
    /// The source and documentation rows are committed, holding `pages` documentation
    /// pages. The count travels with the step so a status line drawn when it arrives
    /// names it.
    DocumentationWritten {
        /// The documentation pages the committed publication holds.
        pages: u64,
    },
    /// The source text trigram index caught up to the published file rows.
    SourceIndexed,
    /// Another process holds the repository index's write lock while history rows wait.
    WaitingForIndexWriter,
    /// The history fill finished waiting for the repository index's write lock.
    IndexWriterWaitEnded,
    /// The files the running source step finished, of the files it covers: files prepared
    /// before [`Self::SourcePrepared`], files written after it. A sync reports them at
    /// every reading while the source step runs.
    Files {
        /// Files prepared, or files whose rows are written.
        done: u64,
        /// Files the preparation selected, or files the write covers.
        total: u64,
    },
}

/// The workspace totals captured by one index publication.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexCounts {
    /// The revision the counts belong to.
    pub revision: String,
    /// Normalized symbol records across all included languages.
    pub symbols: u64,
    /// Edges in the captured workspace index.
    pub edges: u64,
}

impl IndexCounts {
    /// The step that reports these counts as prepared.
    pub(crate) const fn prepared(&self) -> IndexProgress {
        IndexProgress::SourcePrepared {
            symbols: self.symbols,
            edges: self.edges,
        }
    }

    pub(crate) fn capture(reads: &rift_server::ReadService) -> Self {
        Self {
            revision: reads.tree_revision().to_owned(),
            symbols: u64::try_from(reads.symbol_count()).unwrap_or(u64::MAX),
            edges: u64::try_from(reads.static_use_count()).unwrap_or(u64::MAX),
        }
    }
}

pub use rift_protocol::lock::{SyncWarning, SyncWarningKind};

/// The warnings a publication holds about the files it read, one entry per kind that
/// names at least one file.
pub(crate) fn sync_warnings(reads: &rift_server::ReadService) -> Vec<SyncWarning> {
    let mut grouped = std::collections::BTreeMap::<SyncWarningKind, Vec<String>>::new();
    for warning in reads.workspace_index().warnings() {
        let kind = if warning.holds_text() {
            SyncWarningKind::HeldUnparsed
        } else {
            SyncWarningKind::LeftOut
        };
        grouped
            .entry(kind)
            .or_default()
            .push(warning.path().as_str().to_owned());
    }
    for (path, _) in reads.chunked_text_files() {
        grouped
            .entry(SyncWarningKind::Chunked)
            .or_default()
            .push(path.as_str().to_owned());
    }
    grouped
        .into_iter()
        .map(|(kind, paths)| SyncWarning { kind, paths })
        .collect()
}

/// What a completed sync published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncResult {
    /// Counts of the workspace publication.
    pub counts: IndexCounts,
    /// Git revisions written during this sync.
    pub revisions_written: usize,
    /// Documentation pages the publication holds.
    pub pages: u64,
    /// The files the publication left out, held unparsed, or split into chunks.
    pub warnings: Vec<SyncWarning>,
}

/// The syncs one command runs, one index after another.
///
/// A linked worktree's index is laid over the main worktree's, as a serving process lays it:
/// only the files that differ are analyzed, and only what they touch is resolved. The run
/// takes the index the main worktree's own sync left, or builds it once when at least two
/// linked worktrees of the repository are still to sync. One linked worktree alone builds
/// its whole index.
#[derive(Debug)]
pub struct SyncRun {
    memory: Arc<OfflineMemory>,
    pub(crate) state: tokio::sync::Mutex<crate::server::maintenance::RunState>,
    history_wait: Duration,
}

/// One command uses the budget a server would start with for each repository.
/// Subsequent worktrees and profiles keep it even if the main file changes.
#[derive(Debug, Default)]
struct OfflineMemory(std::sync::Mutex<std::collections::BTreeMap<PathBuf, u64>>);

impl OfflineMemory {
    fn for_repository(
        &self,
        repository: &rift_history::Repository,
        current: &crate::validation::ConfigurationState,
    ) -> u64 {
        let mut limits = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *limits
            .entry(repository.common_directory().to_owned())
            .or_insert_with(|| match repository.main_worktree_root() {
                Some(main) if main != repository.root() => {
                    crate::validation::ConfigurationState::accept(&main).index_memory()
                }
                _ => current.index_memory(),
            })
    }
}

impl Default for SyncRun {
    fn default() -> Self {
        Self::over(Vec::new())
    }
}

impl SyncRun {
    /// A run that will sync the indexes at `roots`, each named as its sync names it.
    #[must_use]
    pub fn over(roots: Vec<PathBuf>) -> Self {
        Self {
            memory: Arc::default(),
            state: tokio::sync::Mutex::new(crate::server::maintenance::RunState::over(roots)),
            history_wait: rift_index::HistoryFillWait::DEFAULT_BUDGET,
        }
    }
}

/// Syncs one index in a run of its own; see [`sync_in`].
///
/// # Errors
/// As [`sync_in`].
pub async fn sync(
    root: &Path,
    checkout: BuildCheckout,
    selection: (SyncMode, Option<u64>),
    progress: &(impl Fn(IndexProgress) + Sync),
) -> Result<SyncResult, RiftError> {
    let run = SyncRun::default();
    Box::pin(sync_in(&run, root, checkout, selection, progress)).await
}

/// Builds the workspace index and analyzes the selected Git revisions in one pass, as the
/// next sync of `run`. `max_revisions` bounds those revisions in total; absent, the sync
/// selects what `[providers.history]` configures.
///
/// # Errors
/// Reports an invalid revision limit, refused configuration, concurrent writers, or a failed
/// publication or history write.
///
/// # Cancel safety
/// Dropping the future cancels the history analysis between paths. The task keeps the sync
/// lock until it exits, and a later sync resumes from committed transactions.
pub async fn sync_in(
    run: &SyncRun,
    root: &Path,
    checkout: BuildCheckout,
    (mode, max_revisions): (SyncMode, Option<u64>),
    progress: &(impl Fn(IndexProgress) + Sync),
) -> Result<SyncResult, RiftError> {
    let mut state = run.state.lock().await;
    state.starts(root);
    accept_revisions(max_revisions)?;
    let launch_root = root.to_path_buf();
    let memory = Arc::clone(&run.memory);
    let (sync_lock, guard, configuration) = tokio::task::spawn_blocking(move || {
        let identity = Arc::new(crate::storage::WorkspaceIdentity::open(&launch_root)?);
        state::ensure_directory(&identity.state)?;
        let mut configuration = crate::validation::ConfigurationState::accept(&launch_root);
        if let Err(error) = &configuration.accepted {
            return Err((**error).clone());
        }
        if let Some(repository) = rift_history::Repository::discover(&launch_root)? {
            configuration.startup_memory = Some(memory.for_repository(&repository, &configuration));
        }
        identity.check(&launch_root)?;
        let sync_lock = Arc::new(state::SyncLock::claim(&identity.state)?);
        let guard = Arc::new(crate::election::claim_location(
            identity,
            crate::election::lock_past_probes,
        )?);
        Ok::<_, RiftError>((sync_lock, guard, configuration))
    })
    .await
    .map_err(|error| unavailable("prepare index sync", error))??;
    let storage = WorkspaceStorage::open_elected(root, guard).await?;
    let workspace = Arc::clone(&storage.identity);
    let history_lock = Arc::clone(&sync_lock);
    let cancellation = CancellationToken::new();
    let _cancel = cancellation.clone().drop_guard();
    let history_configuration = configuration.clone();
    let history = tokio::task::spawn_blocking(move || {
        let _lock = history_lock;
        history::sync(
            &workspace,
            &history_configuration,
            (mode, max_revisions),
            &cancellation,
        )
    });
    let (counts, revisions_written) = tokio::join!(
        crate::server::maintenance::sync_workspace(
            root,
            storage.clone(),
            Box::new(configuration),
            checkout,
            ((mode, max_revisions), run.history_wait),
            &mut state,
            progress
        ),
        history
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let index_shutdown = storage.database().shutdown(deadline).await;
    let logs_shutdown = crate::http::close_logs(Some(&*storage.logs()), deadline).await;
    drop(storage);
    let (counts, pages, warnings) = counts?;
    index_shutdown.and(logs_shutdown)?;
    let revisions_written =
        revisions_written.map_err(|error| unavailable("sync index history", error))??;
    drop(sync_lock);
    Ok(SyncResult {
        counts,
        revisions_written,
        pages,
        warnings,
    })
}

/// Starts a detached one-shot sync and returns its process ID; with `selection` arguments
/// (`--projects`, `--worktree`, `--worktrees`, `--project`), the one process runs that whole
/// selection, one index after another.
///
/// # Errors
/// Reports invalid revision limits, a held workspace election, or a failed launch.
pub fn spawn_sync(
    root: &Path,
    (mode, max_revisions): (SyncMode, Option<u64>),
    selection: &[String],
) -> Result<u32, RiftError> {
    accept_revisions(max_revisions)?;
    let directory = state::state_directory(root)?;
    if let Err(error) = crate::validation::ConfigurationState::accept(root).accepted {
        return Err((*error).clone());
    }
    if state::sync_running(&directory)? {
        return Err(unavailable(
            "sync index",
            "another process holds the workspace index",
        ));
    }
    // With a selection, the detached sync hands each served index to its server itself.
    if selection.is_empty() && crate::election::election_held(&directory) {
        return errors::mcp::election_already_serving().fail();
    }
    state::spawn(
        root,
        &directory,
        (mode.argument(), max_revisions, selection),
    )
}

/// Claims the workspace's sync lock for a sync this process runs, so `rift index info`
/// reads the workspace as syncing until the lock drops.
///
/// # Errors
/// Reports another sync holding the lock or an unreadable state directory.
pub(crate) fn claim_sync(directory: &Path) -> Result<state::SyncLock, RiftError> {
    state::SyncLock::claim(directory)
}

/// What a prune removed, and the size of the repository index before and after.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Pruned {
    /// Git revisions removed.
    pub revisions: usize,
    /// Bytes of the repository database and its write-ahead log before the prune.
    pub bytes_before: u64,
    /// Bytes of the same files after it.
    pub bytes_after: u64,
    /// Bytes the repository keeps on its freelist after the prune: space a
    /// compaction returns to the file system.
    pub free_bytes: u64,
    /// Whether the history stores were left whole because the repository's reference format
    /// does not let Rift read which commits are in use.
    pub history_kept: bool,
}

/// Writes each skipped checkout to the project's log without sending the
/// individual warnings through the command's terminal subscriber.
///
/// # Errors
/// Reports a failure to open or write the project log.
pub async fn log_prune_skips(
    root: &Path,
    skipped: &std::collections::BTreeMap<PathBuf, String>,
) -> Result<(), RiftError> {
    let identity = crate::storage::WorkspaceIdentity::open(root)?;
    if identity.repository.is_none() {
        return Err(unavailable(
            "log skipped worktrees",
            "the checkout is no longer available",
        ));
    }
    state::ensure_directory(&identity.state)?;
    let store = crate::storage::command_logs(&identity).await?;
    let retention = crate::logs_configuration(root).retention_records;
    let now = i64::try_from(unix_millis(std::time::SystemTime::now())).unwrap_or(i64::MAX);
    let records = skipped
        .iter()
        .map(|(worktree, reason)| {
            rift_tracing::LogRecord::new(
                now,
                "warn",
                module_path!(),
                "history",
                "history.prune",
                "skipped shared history because a worktree's settings could not be read",
                &serde_json::json!({"worktree": worktree.display().to_string(), "error": reason})
                    .to_string(),
            )
        })
        .collect::<Vec<_>>();
    for batch in records.chunks(rift_tracing::LOG_BATCH_RECORDS_MAX) {
        store.append(batch, retention).await?;
    }
    Ok(())
}

pub(crate) fn prune_stopped() -> RiftError {
    unavailable(
        "prune index history",
        "the server stopped before the prune ran",
    )
}

pub(crate) async fn prune_served(
    lane: &crate::blocking::ReadLane,
    workspace: Arc<crate::storage::WorkspaceIdentity>,
    stop: CancellationToken,
    mut job: crate::index_prune::PruneJob,
) -> Result<(Pruned, crate::index_prune::PruneJob), RiftError> {
    let runtime = tokio::runtime::Handle::current();
    let memory = lane.memory_limit();
    lane.run_lending(
        "prune index history",
        stop.clone(),
        move |stop, _, capacity| {
            if stop.is_cancelled() {
                return Err(prune_stopped());
            }
            let status = Arc::clone(&job.status);
            let report = |action: &str, counts| {
                crate::served_jobs::locked(&status).progress = Some((action.to_owned(), counts));
            };
            workspace.check(&workspace.path)?;
            let target = job.target(&workspace.path)?;
            let pruned = job.run.prune_with(
                &target,
                Some(memory),
                &|visited, total| report("checking worktree history", Some((visited, total))),
                &|action, counts| report(action, counts),
                stop,
                &|location, scope| {
                    let status = Arc::clone(&status);
                    let keep: history::KeptCommits = Box::new(move |writer| {
                        scope.keep(writer, &|action| {
                            crate::served_jobs::locked(&status).progress = Some((action.to_owned(), None));
                        })
                    });
                    capacity.give_back();
                    let result = runtime.block_on(async {
                        tokio::select! {
                            () = stop.cancelled() => Err(prune_stopped()),
                            pruned = crate::history::prune_store(location, keep, stop.clone()) => pruned,
                        }
                    });
                    capacity.take()?;
                    Ok(result?.revisions)
                },
            )?;
            Ok((pruned, job))
        },
    )
    .await
    .map_err(|error| {
        // Cancellation can reach the admission queue before the worker starts.
        if stop.is_cancelled() && error.slug() == errors::server::read_cancelled::SLUG {
            prune_stopped()
        } else {
            error
        }
    })
}

/// Removes stored Git revisions of the repository at `root` and its worktrees, and the
/// stored state and index data of worktrees that were removed. Every
/// worktree's checked-out commit stays, and so do the commits its `[providers.history]`
/// configuration selects. Reports `progress` as each worktree's history store is visited,
/// counted out of the worktrees. A project outside Git prunes nothing. A linked checkout
/// with unreadable history settings protects the entire shared history from trimming.
/// A repository with reftable references keeps its history stores whole.
///
/// # Errors
/// Reports a refused repository or a refused configuration at `root`, a worktree whose
/// checked-out commit cannot be read, a held history writer, or a failed trim.
pub fn prune(root: &Path, progress: &dyn Fn(usize, usize)) -> Result<Pruned, RiftError> {
    PruneRun::default().prune(root, progress, &|_, _| {})
}

/// Compacts the repository index of a Git workspace, or merges an unversioned workspace's
/// full-text index segments, and checkpoints the write-ahead log. Answers whether it
/// compacted the repository index.
///
/// # Errors
/// Reports a missing index, a held workspace election, or a database failure.
pub async fn compact(
    root: &Path,
    progress: &(dyn Fn(IndexCompactStep) + Sync),
) -> Result<bool, RiftError> {
    let root = root.to_path_buf();
    progress(IndexCompactStep::Repository);
    let (steps, mut received) = tokio::sync::mpsc::unbounded_channel();
    let work = tokio::task::spawn_blocking(move || {
        let guard = Arc::new(crate::election::claim_past_probes(&root)?);
        let identity = guard.validate_workspace(&root)?;
        let shared = identity.compact(&|step| {
            let _ = steps.send(step);
        })?;
        let path = if shared {
            None
        } else {
            let path = rift_index::DatabaseName::Index.path(&identity.state);
            state::regular_file(&path)?.then_some(path)
        };
        if path.is_none() && !shared {
            return Err(unavailable(
                "compact index",
                "the workspace has no saved index",
            ));
        }
        Ok::<_, RiftError>((path, guard, crate::storage::configured_pool(&root)))
    });
    while let Some(step) = received.recv().await {
        progress(step);
    }
    let (path, guard, pool) = work
        .await
        .map_err(|error| unavailable("compact index", error))??;
    let Some(path) = path else {
        return Ok(true);
    };
    let database = rift_index::WorkspaceDatabase::open_with_owner(
        &path,
        rift_index::DatabaseName::Index,
        pool,
        Some(guard),
    )
    .await?;
    let compacted = database.compact_index(progress).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let closed = database.shutdown(deadline).await;
    compacted.and(closed).map(|()| false)
}

/// Refuses a revision limit outside the range `providers.history.max_revisions` accepts.
pub(crate) fn accept_revisions(revisions: Option<u64>) -> Result<(), RiftError> {
    if revisions.is_some_and(|revisions| !(1..=HISTORY_REVISIONS_MAX).contains(&revisions)) {
        return Err(unavailable(
            "select Git revisions",
            format!("expected a revision limit from 1 to {HISTORY_REVISIONS_MAX}"),
        ));
    }
    Ok(())
}

pub(crate) fn unavailable(operation: &'static str, detail: impl std::fmt::Display) -> RiftError {
    errors::server::read_unavailable()
        .operation(operation)
        .detail(detail.to_string())
        .error()
}

#[cfg(test)]
mod tests;
