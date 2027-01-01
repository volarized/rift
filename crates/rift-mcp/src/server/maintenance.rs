//! One-shot workspace preparation through the server's publication and lexical lane.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rift_error::RiftError;
use rift_index::{FileProgress, HistoryFillWait, WorkspaceIndexLimits};
use rift_protocol::identity::SymbolNamespace;

use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use super::{AssembleOptions, AssembledServer, RiftMcp, absolute_root};
use crate::blocking::WorkerLanes;
use crate::collection_gate::{CollectionBuild, CollectionTurn};
use crate::index_management::{
    IndexCounts, IndexProgress, SyncMode, SyncResult, SyncWarning, SyncWarningKind, sync_warnings,
    unavailable,
};
use crate::peers::PeerIndexes;
use crate::validation::{
    IndexState, IndexSupervisorContext, IndexValidation, LexicalLane, LexicalWrite,
    PublishedWorkspace, prepare_initial_workspace, unwatched, workspace_context_reader,
};
use crate::{BuildCheckout, WorkspaceStorage};

const SYNC_WRITE_TIMEOUT: Duration = Duration::from_secs(3_600);
/// How often a served sync reads whether the server's workspace preparation finished.
const PREPARATION_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How often a sync reads the published snapshot to advance its symbol and edge counters
/// while the preparation runs, and how often it reports the files its source step finished.
const COUNT_INTERVAL: Duration = Duration::from_millis(250);

/// The symbols and edges a sync has added to its counters so far.
#[derive(Debug, Default)]
struct Counted {
    symbols: u64,
    edges: u64,
}

/// Adds what `published` holds beyond what `counted` already added to `index.symbols` and
/// `index.edges`, so the counters follow each snapshot the preparation publishes.
fn count_published(
    published: &crate::validation::PublishedWorkspace,
    counted: &std::sync::Mutex<Counted>,
) {
    let symbols = u64::try_from(published.reads.symbol_count()).unwrap_or(u64::MAX);
    let edges = u64::try_from(published.reads.static_use_count()).unwrap_or(u64::MAX);
    let mut counted = counted
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::metrics::INDEX_SYMBOLS.add(symbols.saturating_sub(counted.symbols));
    crate::metrics::INDEX_EDGES.add(edges.saturating_sub(counted.edges));
    counted.symbols = counted.symbols.max(symbols);
    counted.edges = counted.edges.max(edges);
}

/// Reads the published snapshot every [`COUNT_INTERVAL`] and advances the counters by what
/// it adds, until the returned guard drops.
fn watch_published(
    state: &Arc<tokio::sync::RwLock<crate::validation::IndexState>>,
    counted: &Arc<std::sync::Mutex<Counted>>,
) -> AbortOnDrop {
    let state = Arc::clone(state);
    let counted = Arc::clone(counted);
    AbortOnDrop(tokio::spawn(async move {
        let mut ticks = tokio::time::interval(COUNT_INTERVAL);
        loop {
            ticks.tick().await;
            let (current, _) = state.read().await.snapshot();
            count_published(&current, &counted);
        }
    }))
}

/// Runs `work` while `counting` reports the files the source step finished, and answers
/// what `work` answers.
async fn counting_files<T>(
    work: impl Future<Output = T>,
    counting: impl Future<Output = Infallible>,
) -> T {
    tokio::select! {
        output = work => output,
        never = counting => match never {},
    }
}

/// Reports, every [`COUNT_INTERVAL`], the files the source step finished of the files it
/// covers: the preparation's prepared and selected files from the publication in `state`
/// until the sync sets `writing`, then the files its write finished of the file rows it
/// writes. Both are atomic counters the running work advances, so a reading takes no lock
/// beyond the publication read.
async fn report_files(
    state: &RwLock<IndexState>,
    writing: &OnceLock<Arc<FileProgress>>,
    progress: &(impl Fn(IndexProgress) + Sync),
) -> Infallible {
    let wide = |count: usize| u64::try_from(count).unwrap_or(u64::MAX);
    let mut ticks = tokio::time::interval(COUNT_INTERVAL);
    loop {
        ticks.tick().await;
        let files = if let Some(files) = writing.get() {
            Some(files.read())
        } else {
            let (current, _) = state.read().await.snapshot();
            current.preparation.as_ref().and_then(|preparation| {
                let total = preparation.total?;
                Some((wide(preparation.progress.files().min(total)), wide(total)))
            })
        };
        if let Some((done, total)) = files {
            progress(IndexProgress::Files { done, total });
        }
    }
}

/// The one `DocumentationWritten` step of a sync.
///
/// The step names the sync's own pages: the ones its preparation read ahead of the sources,
/// or the ones of the publication the sync hands its write for, whichever comes first. A
/// sync that fails before either reports no step.
#[derive(Debug, Default)]
pub(super) struct PagesReport {
    reported: OnceLock<u64>,
}

impl PagesReport {
    /// Reports the pages `published` holds, unless the sync already reported its pages.
    pub(super) fn report(
        &self,
        published: &PublishedWorkspace,
        progress: &(impl Fn(IndexProgress) + Sync),
    ) {
        let sources = published
            .reads
            .documentation_snapshot()
            .index()
            .sources
            .len();
        self.report_count(u64::try_from(sources).unwrap_or(u64::MAX), progress);
    }

    /// Reports `pages`, unless the sync already reported its pages.
    fn report_count(&self, pages: u64, progress: &(impl Fn(IndexProgress) + Sync)) {
        if self.reported.set(pages).is_ok() {
            progress(IndexProgress::DocumentationWritten { pages });
        }
    }

    /// The pages the sync reported, or none before it reported.
    pub(super) fn pages(&self) -> Option<u64> {
        self.reported.get().copied()
    }
}

/// Reports the pages once the preparation in `state` read them ahead of the sources, looked
/// at every [`COUNT_INTERVAL`] beside the source step. Only a sync that runs its own
/// preparation watches.
async fn watch_pages(
    state: &RwLock<IndexState>,
    report: &PagesReport,
    progress: &(impl Fn(IndexProgress) + Sync),
) -> Infallible {
    let mut ticks = tokio::time::interval(COUNT_INTERVAL);
    loop {
        ticks.tick().await;
        let (current, _) = state.read().await.snapshot();
        let counted = current
            .preparation
            .as_ref()
            .and_then(|preparation| preparation.progress.pages());
        if let Some(pages) = counted {
            report.report_count(pages, progress);
        }
    }
}

/// Aborts the task it holds when dropped, whichever way the sync leaves.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The index of a main worktree, held while the linked worktrees of its repository sync one
/// after another: each of them is laid over it, as a serving process lays them.
#[derive(Debug)]
pub(crate) struct MainIndex {
    /// The canonical root of the main worktree.
    root: PathBuf,
    /// Names the publication below to the preparation of each linked worktree.
    peers: PeerIndexes,
    /// Shared with each linked worktree, as is the content cache in them.
    lanes: WorkerLanes,
    /// `peers` holds the publication and its validation weakly.
    _published: Arc<RwLock<IndexState>>,
    _validation: Arc<IndexValidation>,
}

impl MainIndex {
    /// Builds the index of the main worktree at `root` in memory. Files the repository's
    /// store holds are not parsed again. Nothing is recorded for the main worktree: a sync of
    /// its own writes its index.
    ///
    /// # Errors
    /// Reports a refused configuration, another process that builds this worktree's index, or
    /// a failed preparation.
    async fn prepared(
        root: PathBuf,
        memory: u64,
        progress: &(impl Fn(IndexProgress) + Sync),
    ) -> Result<Self, RiftError> {
        let claimed = root.clone();
        // The build takes its revisions from the state directory, one process at a time.
        // Without that directory it takes none from there.
        let _claim = tokio::task::spawn_blocking(move || {
            claimed
                .join(rift_core::constants::RIFT_STATE_DIRECTORY)
                .is_dir()
                .then(|| crate::claim(&claimed))
                .transpose()
        })
        .await
        .map_err(|error| unavailable("prepare main index", error))??;
        let mut configuration = RiftMcp::startup_configuration(&root).await?;
        configuration.startup_memory = Some(memory);
        if let Err(error) = &configuration.accepted {
            return Err((**error).clone());
        }
        let limits = WorkspaceIndexLimits::default();
        let mut lanes =
            WorkerLanes::for_configuration(&configuration.worker_configuration(), None)?;
        let content_cache = lanes.content_cache();
        let repository_root = root.clone();
        lanes.content_cache = lanes
            .read
            .run("repository index open", move || {
                content_cache.for_workspace(&repository_root)
            })
            .await?;
        let files_max = configuration.index_limits(limits)?.files_max();
        let (validation, _invalidations) = IndexValidation::new_for_sync(files_max);
        let _cancel = validation.cancellation.clone().drop_guard();
        let current = RiftMcp::empty_publication(
            &root,
            &SymbolNamespace::Local,
            limits,
            &configuration,
            &validation,
            &lanes,
        )
        .await?;
        let published = Arc::new(RwLock::new(IndexState {
            current,
            failure: None,
        }));
        let peers = PeerIndexes::new(&root);
        peers.serve(&root, &published, &validation);
        let context = IndexSupervisorContext {
            root: root.clone(),
            limits,
            published: Arc::clone(&published),
            validation: Arc::clone(&validation),
            lanes: lanes.clone(),
            population: None,
            lexical: None,
            context_reader: workspace_context_reader(),
            peers: Some(peers.clone()),
        };
        let writing = OnceLock::new();
        counting_files(
            prepare_initial_workspace(&context),
            report_files(&published, &writing, progress),
        )
        .await?;
        if published.read().await.current.preparation.is_some() {
            return Err(unavailable(
                "prepare main index",
                "workspace preparation did not finish",
            ));
        }
        Ok(Self {
            root,
            peers,
            lanes,
            _published: published,
            _validation: validation,
        })
    }

    /// The index `server`, a finished one-shot build of the main worktree at `root`, holds.
    fn published_by(server: &RiftMcp, root: PathBuf) -> Option<Self> {
        Some(Self {
            root,
            peers: server.peers.clone()?,
            lanes: server.lanes.clone(),
            _published: Arc::clone(&server.published),
            _validation: Arc::clone(&server.validation),
        })
    }
}

/// The canonical root of the main worktree when `root` is the root of a worktree, and whether
/// `root` is a linked one. `None` for a folder below a worktree's root, outside Git, and in a
/// repository without a main worktree.
fn main_worktree_of(root: &Path) -> Option<(PathBuf, bool)> {
    let repository = rift_history::Repository::open(root).ok()?;
    let main = repository.main_worktree_root()?;
    let worktree = std::fs::canonicalize(repository.worktree_root()).ok()?;
    let root = std::fs::canonicalize(root).ok()?;
    let linked = root != main;
    (root == worktree).then_some((main, linked))
}

/// What one run keeps between its syncs.
#[derive(Debug, Default)]
pub(crate) struct RunState {
    main: Option<MainIndex>,
    /// The folders whose sync did not start yet.
    waiting: Vec<PathBuf>,
}

impl RunState {
    pub(crate) const fn over(waiting: Vec<PathBuf>) -> Self {
        Self {
            main: None,
            waiting,
        }
    }

    /// Records that the sync of `root` starts.
    pub(crate) fn starts(&mut self, root: &Path) {
        if let Some(position) = self.waiting.iter().position(|waiting| waiting == root) {
            self.waiting.remove(position);
        }
    }

    /// Readies the main worktree's index for the sync of `root`, and answers the canonical
    /// root of the main worktree when `root` is that worktree.
    ///
    /// A linked worktree finds the index the run holds of its main worktree. When the run
    /// holds none, that index is built if another linked worktree of the repository waits:
    /// for one worktree alone, two builds cost more than its own. For every other folder the
    /// run lets go of what it holds, so a whole build has the memory for itself.
    ///
    /// A main worktree whose index cannot be built leaves none: the linked worktree then
    /// derives every file itself.
    ///
    /// # Errors
    /// Reports a stopped blocking task.
    async fn ready_for(
        &mut self,
        root: &Path,
        memory: u64,
        progress: &(impl Fn(IndexProgress) + Sync),
    ) -> Result<Option<PathBuf>, RiftError> {
        let folder = root.to_path_buf();
        let waiting = self.waiting.clone();
        let (place, shared) = tokio::task::spawn_blocking(move || {
            let place = main_worktree_of(&folder);
            let shared = place.as_ref().is_some_and(|place| {
                place.1
                    && waiting
                        .iter()
                        .any(|other| main_worktree_of(other).as_ref() == Some(place))
            });
            (place, shared)
        })
        .await
        .map_err(|error| unavailable("sync index", error))?;
        let (own, base) = match place {
            Some((main, true)) => (None, Some(main)),
            Some((main, false)) => (Some(main), None),
            None => (None, None),
        };
        if self.main.as_ref().map(|held| &held.root) == base.as_ref() {
            return Ok(own);
        }
        // Dropped before the next whole index is built.
        self.main = None;
        let Some(main) = base.filter(|_| shared) else {
            return Ok(own);
        };
        match Box::pin(MainIndex::prepared(main.clone(), memory, progress)).await {
            Ok(prepared) => self.main = Some(prepared),
            Err(error) => rift_tracing::warn!(
                component = "index",
                operation = "index.build",
                root = %root.display(),
                base = %main.display(),
                %error,
                "the main worktree's index could not be built; the linked worktree derives \
                 every file"
            ),
        }
        Ok(own)
    }
}

/// The one-shot build of the checkout at `root`, laid over `main`, the index of its main
/// worktree, when there is one.
async fn assembled_once(
    root: &Path,
    storage: Option<WorkspaceStorage>,
    checkout: BuildCheckout,
    main: Option<&MainIndex>,
    configuration: Box<crate::validation::ConfigurationState>,
) -> Result<AssembledServer, RiftError> {
    let root = absolute_root(root)?;
    let peers = main.map_or_else(|| PeerIndexes::new(&root), |main| main.peers.clone());
    RiftMcp::assemble_with_executor(
        root,
        WorkspaceIndexLimits::default(),
        unwatched,
        LexicalLane::spawn,
        AssembleOptions {
            owner: SymbolNamespace::Local,
            storage,
            checkout,
            history_gate: None,
            lanes: main.map(|main| main.lanes.clone()),
            sync_configuration: Some(configuration),
            peers: Some(peers),
        },
    )
    .await
}

/// Builds and stores the index of the checkout at `root`. A linked worktree is laid over the
/// main worktree's index when `run` holds it; a main worktree leaves its own there for the
/// linked ones that follow.
pub(crate) async fn sync_workspace(
    root: &Path,
    storage: WorkspaceStorage,
    configuration: Box<crate::validation::ConfigurationState>,
    checkout: BuildCheckout,
    ((mode, max_revisions), history_wait): ((SyncMode, Option<u64>), Duration),
    run: &mut RunState,
    progress: &(impl Fn(IndexProgress) + Sync),
) -> Result<(IndexCounts, u64, Vec<SyncWarning>), RiftError> {
    let own = run
        .ready_for(root, configuration.index_memory(), progress)
        .await?;
    let mut assembled = assembled_once(
        root,
        Some(storage),
        checkout,
        run.main.as_ref(),
        configuration,
    )
    .await?;
    let lane = assembled.server.lexical.clone();
    assembled.context.lexical = None;
    let state = Arc::clone(&assembled.server.published);
    let writing = OnceLock::new();
    // The pages count lands before the step reaches `progress`, which draws the finished
    // docs line from it.
    let report = |step| {
        if let IndexProgress::DocumentationWritten { pages } = step {
            crate::metrics::INDEX_PAGES.add(pages);
        }
        progress(step);
    };
    let pages = PagesReport::default();
    let work = async {
        let counted = Arc::new(std::sync::Mutex::new(Counted::default()));
        let watch = watch_published(&state, &counted);
        let (preparing, _) = state.read().await.snapshot();
        prepare_initial_workspace(&assembled.context).await?;
        drop(watch);
        // A preparation shorter than the interval of `watch_pages` still names its own count.
        if let Some(read) = preparing
            .preparation
            .as_ref()
            .and_then(|preparation| preparation.progress.pages())
        {
            pages.report_count(read, &report);
        }
        let (published, _) = state.read().await.snapshot();
        if published.preparation.is_some() {
            return Err(unavailable(
                "sync index",
                "workspace preparation did not finish",
            ));
        }
        count_published(&published, &counted);
        let files = start_writing(&published, &writing);
        progress(IndexCounts::capture(&published.reads).prepared());
        let index = assembled.server.search_index_handle();
        let (published, history_warnings) = write_publication(
            &published,
            (
                &assembled.context.lanes,
                assembled.context.validation.cancellation.clone(),
            ),
            (&lane, &index, &files),
            ((mode, max_revisions), history_wait),
            None,
            (&pages, &report),
            None,
        )
        .await?;
        let mut warnings = sync_warnings(&published.reads);
        warnings.extend(history_warnings);
        Ok::<_, RiftError>((IndexCounts::capture(&published.reads), warnings))
    };
    let watching = async {
        tokio::select! {
            never = report_files(&state, &writing, progress) => never,
            never = watch_pages(&state, &pages, &report) => never,
        }
    };
    let (counts, warnings) = counting_files(Box::pin(work), watching).await?;
    if let Some(main) = own {
        run.main = MainIndex::published_by(&assembled.server, main);
    }
    Ok((counts, pages.pages().unwrap_or_default(), warnings))
}

/// The count of the sync's write over the file rows `published` holds, set in `writing`
/// before the sync reports its publication prepared.
fn start_writing(
    published: &PublishedWorkspace,
    writing: &OnceLock<Arc<FileProgress>>,
) -> Arc<FileProgress> {
    Arc::clone(
        writing
            .get_or_init(|| Arc::new(FileProgress::over(published.reads.repository_file_count()))),
    )
}

/// How far the build of a worktree's publication stands.
#[derive(Debug)]
pub(crate) enum BackgroundProgress {
    /// The preparation runs; `percent` of its files are prepared, at most 99.
    Preparing { percent: u8 },
    /// The publication answers everything observed; [`RiftMcp::live_index`] says whether it
    /// holds the files on disk.
    Ready(IndexCounts),
    /// The build failed.
    Failed,
}

impl RiftMcp {
    /// Runs a sync in this serving process over the publication it serves: waits for its
    /// preparation, commits the publication's rows in `mode`, and catches the source text
    /// index up. The history lane fills the selected revisions alongside, at most
    /// `max_revisions` in total when given.
    ///
    /// # Errors
    ///
    /// Reports an invalid revision limit, another sync holding the workspace, a server
    /// with no index open, or a failed write.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops the sync between its steps; committed rows stay, and a
    /// later sync resumes from them.
    pub(crate) async fn sync_served(
        &self,
        (mode, max_revisions): (SyncMode, Option<u64>),
        ticket: &CollectionBuild,
        progress: &(impl Fn(IndexProgress) + Sync),
    ) -> Result<SyncResult, RiftError> {
        let state = self
            .validation
            .workspace
            .get()
            .map(|workspace| workspace.state.clone())
            .ok_or_else(|| unavailable("prepare index sync", "no workspace state"))?;
        let _sync_lock =
            tokio::task::spawn_blocking(move || crate::index_management::claim_sync(&state))
                .await
                .map_err(|error| unavailable("prepare index sync", error))??;
        let cancellation = self.validation.cancellation.child_token();
        let _cancel = cancellation.clone().drop_guard();
        let lane = &self.lexical;
        let writing = OnceLock::new();
        let pages = PagesReport::default();
        let work = async {
            let published = self.prepared("sync index").await?;
            // Stay queued until the first collection turn, before reporting any progress.
            let first = ticket.turn(&cancellation).await.ok_or_else(stopped)?;
            // The file may have changed while this sync waited behind another worktree.
            let root = self.root.clone();
            self.lanes
                .read
                .run("sync configuration", move || {
                    rift_server::load_configuration(&root).map(drop)
                })
                .await?;
            let files = start_writing(&published, &writing);
            progress(IndexCounts::capture(&published.reads).prepared());
            let index = self.search_index_handle();
            let history = async {
                match &self.history {
                    Some(history) => history.sync(max_revisions, mode == SyncMode::Full).await,
                    None => Ok(0),
                }
            };
            let (written, revisions) = tokio::join!(
                write_publication(
                    &published,
                    (&self.lanes, cancellation),
                    (lane, &index, &files),
                    ((mode, max_revisions), HistoryFillWait::DEFAULT_BUDGET),
                    Some(&*self.published),
                    (&pages, progress),
                    Some((ticket, first)),
                ),
                history
            );
            Ok::<_, RiftError>((written?, revisions?))
        };
        let ((published, history_warnings), revisions_written) = counting_files(
            Box::pin(work),
            report_files(&self.published, &writing, progress),
        )
        .await?;
        let mut warnings = sync_warnings(&published.reads);
        warnings.extend(history_warnings);
        Ok(SyncResult {
            counts: IndexCounts::capture(&published.reads),
            revisions_written,
            pages: pages.pages().unwrap_or_default(),
            warnings,
        })
    }

    /// The epoch and the counts of the publication once it answers the current tree, waiting
    /// for it without starting a build.
    pub(crate) async fn indexed(&self) -> (u64, IndexCounts) {
        loop {
            let changed = self.validation.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (published, _) = self.published.read().await.snapshot();
            if published.preparation.is_none()
                && published.epoch == self.validation.observed_epoch()
            {
                return (published.epoch, IndexCounts::capture(&published.reads));
            }
            drop(published);
            changed.await;
        }
    }

    /// The epoch and the counts of the publication when it holds the files on disk now.
    ///
    /// The observed epoch alone does not say so: after a checkout the watch may report the
    /// changed files later than the `HEAD` move. This compares the files with the
    /// publication as a read does. When they differ, it asks for the rebuild a read asks for,
    /// which names the changed files, and answers nothing.
    pub(crate) async fn live_index(&self) -> Option<(u64, IndexCounts)> {
        let (published, _) = self.published.read().await.snapshot();
        if published.preparation.is_some() || published.epoch != self.validation.observed_epoch() {
            return None;
        }
        let (tree, configuration) = match self.capture_tree(&published).await {
            Ok(captured) => captured,
            Err(error) => {
                rift_tracing::debug!(
                    component = "index",
                    operation = "worktree.indexing",
                    %error,
                    "the files could not be compared with the publication"
                );
                return None;
            }
        };
        let configuration_matches = configuration == published.configuration.file_state;
        if tree.is_current() && configuration_matches {
            return Some((published.epoch, IndexCounts::capture(&published.reads)));
        }
        if published.epoch == self.validation.observed_epoch() {
            let asked = self
                .request_rebuild(
                    &published,
                    (&tree, &configuration),
                    rift_protocol::error::ErrorPhase::Read,
                    1,
                )
                .await;
            if asked.is_err() {
                rift_tracing::debug!(
                    component = "index",
                    operation = "worktree.indexing",
                    "the rebuild of the changed files could not be asked for"
                );
            }
        }
        None
    }

    /// How far the build of the publication stands, for the background indexing of a
    /// worktree no read waits on.
    pub(crate) async fn background_progress(&self) -> BackgroundProgress {
        let (published, failure) = self.published.read().await.snapshot();
        let observed = self.validation.observed_epoch();
        if failure.is_some_and(|(epoch, _)| epoch == observed) {
            return BackgroundProgress::Failed;
        }
        if published.preparation.is_none() && published.epoch == observed {
            return BackgroundProgress::Ready(IndexCounts::capture(&published.reads));
        }
        let status = self.index_status().await;
        let percent = match (status.prepared, status.total) {
            (Some(done), Some(total)) if total > 0 => {
                u8::try_from((done.saturating_mul(100) / total).min(99)).unwrap_or(99)
            }
            _ => 0,
        };
        BackgroundProgress::Preparing { percent }
    }

    /// Stores the rows and provider facts before the workspace can close.
    #[cfg(not(windows))]
    pub(crate) async fn save_background_index(&self) -> Result<(), RiftError> {
        let revision = self
            .published
            .read()
            .await
            .current
            .reads
            .tree_revision()
            .to_owned();
        let operation = "store background index";
        tokio::time::timeout(
            Duration::from_secs(120),
            self.lexical.write_finished(&revision, operation),
        )
        .await
        .map_err(|_| unavailable(operation, "the lexical write did not finish"))??;
        let cache = self.lanes.content_cache();
        self.lanes
            .read
            .run(operation, move || cache.flush_repository())
            .await
    }

    /// Registers a sync of this worktree in the line for the collection lane at asked
    /// priority. The sync keeps the ticket until it ends: its place counts from the
    /// request, through the workspace preparation, until its first turn. The ticket keeps
    /// no lane between the sync's turns.
    pub(crate) fn sync_ticket(&self) -> CollectionBuild {
        self.lanes.gate.sync(&self.root)
    }

    /// The publication once the server's workspace preparation finished, waiting at most
    /// one hour; `operation` names the waiting command in the refusal.
    async fn prepared(
        &self,
        operation: &'static str,
    ) -> Result<Arc<PublishedWorkspace>, RiftError> {
        let _waiting = self.lanes.gate.request_waiting(&self.root);
        self.supervise().await;
        let cancellation = self.validation.cancellation.clone();
        tokio::time::timeout(SYNC_WRITE_TIMEOUT, async {
            loop {
                let (published, _) = self.published.read().await.snapshot();
                if published.preparation.is_none() {
                    return Ok(published);
                }
                tokio::select! {
                    () = cancellation.cancelled() => return Err(stopped()),
                    () = tokio::time::sleep(PREPARATION_POLL_INTERVAL) => {}
                }
            }
        })
        .await
        .map_err(|_| {
            unavailable(
                operation,
                "the workspace preparation did not finish in one hour",
            )
        })?
    }

    /// Prunes history through each scope's existing writer task.
    pub(crate) async fn prune_served(
        &self,
        job: crate::index_prune::PruneJob,
    ) -> Result<
        (
            crate::index_management::Pruned,
            crate::index_prune::PruneJob,
        ),
        RiftError,
    > {
        self.prepared("prune index").await?;
        let workspace = self
            .validation
            .workspace
            .get()
            .cloned()
            .ok_or_else(|| unavailable("prune index", "no workspace state"))?;
        crate::index_management::prune_served(
            &self.lanes.read,
            workspace,
            self.validation.cancellation.clone(),
            job,
        )
        .await
    }

    /// Compacts the shared repository index and this server's workspace index once the
    /// preparation finished. A publication interrupts a running merge. Maintenance
    /// resumes from the committed rows once the writer has finished.
    /// Answers whether the shared repository index was compacted.
    ///
    /// # Errors
    ///
    /// Reports a server with no index open, a stopped server, or a failed merge or
    /// checkpoint.
    pub(crate) async fn compact_served(
        &self,
        progress: &(dyn Fn(rift_protocol::lock::IndexCompactStep) + Sync),
    ) -> Result<bool, RiftError> {
        self.prepared("compact index").await?;
        progress(rift_protocol::lock::IndexCompactStep::Repository);
        let workspace = self
            .validation
            .workspace
            .get()
            .cloned()
            .ok_or_else(|| unavailable("compact index", "no workspace state"))?;
        let (steps, mut received) = tokio::sync::mpsc::unbounded_channel();
        let work = tokio::task::spawn_blocking(move || {
            workspace.compact(&|step| {
                let _ = steps.send(step);
            })
        });
        while let Some(step) = received.recv().await {
            progress(step);
        }
        let repository = work
            .await
            .map_err(|error| unavailable("compact index", error))??;
        self.search_index_handle().compact(progress).await?;
        Ok(repository)
    }
}

/// Seeds the repository generations of the selected revisions from `published`, commits a
/// publication's rows through `lane` in `mode`, seeds the syntax facts, and catches
/// `index`'s source text up. Reports the pages of the publication it hands its write for,
/// unless the sync reported its pages earlier. Once the source step is reported, fills the
/// history rows of the retained commits. Answers the committed publication and the
/// warnings of the history fill.
///
/// With `current`, the publication a serving process publishes into, the write goes to
/// the publication current when it is handed, under the read guard every publisher hands
/// its own write under, so the lane runs the writes in publication order. Without it, the
/// one-shot sync's `published` is the only publication.
async fn write_publication(
    published: &Arc<PublishedWorkspace>,
    (lanes, cancellation): (&WorkerLanes, CancellationToken),
    (lane, index, files): (
        &LexicalLane,
        &Arc<rift_search::SearchIndex>,
        &Arc<FileProgress>,
    ),
    ((mode, max_revisions), history_wait): ((SyncMode, Option<u64>), Duration),
    current: Option<&RwLock<IndexState>>,
    (pages, progress): (&PagesReport, &(impl Fn(IndexProgress) + Sync)),
    admission: Option<(&CollectionBuild, CollectionTurn)>,
) -> Result<(Arc<PublishedWorkspace>, Vec<SyncWarning>), RiftError> {
    let content_cache = lanes.content_cache();
    let commits_max = max_revisions.map_or_else(
        || published.configuration.revisions_max(),
        |revisions| usize::try_from(revisions).unwrap_or(usize::MAX),
    );
    let visibility = published.configuration.source_visibility();
    let derivation = crate::validation::derivation_revision(
        &rift_analysis::analyzer_revision().0,
        &published.configuration,
    );
    let seed_cache = content_cache.clone();
    let seed_reads = Arc::clone(&published.reads);
    let seed_visibility = visibility.clone();
    let fill_selection = (visibility.clone(), derivation.clone());
    let syntax_policy = derivation.clone();
    let seed_files = Arc::clone(files);
    let (ticket, mut first) = admission.unzip();
    let mut before = || collection_batch(ticket, first.take(), &cancellation, lane);
    lanes
        .collection
        .run_steps(
            "seed repository generations",
            cancellation.clone(),
            &mut before,
            move |token, _, capacity| async move {
                let index = seed_reads.workspace_index();
                let step = rift_index::WriteStep::Generations;
                if let Some(view) = seed_cache.repository_view(index.namespace(), &derivation)? {
                    let view = view
                        .with_capacity(capacity)
                        .with_files(Arc::clone(&seed_files), step);
                    std::future::poll_fn(index.seed_steps(
                        &seed_visibility,
                        commits_max,
                        &view,
                        || token.is_cancelled(),
                    ))
                    .await?;
                }
                seed_files.grow(step, 0);
                Ok(())
            },
        )
        .await?;
    let write = match mode {
        SyncMode::Initial => LexicalWrite::Whole,
        SyncMode::Full => LexicalWrite::Refresh,
    };
    let published = match current {
        Some(state) => hand_current(state, lane, (write, files), &cancellation).await?,
        None if lane.request_counted(write, Arc::clone(published), Arc::clone(files)) => {
            Arc::clone(published)
        }
        None => return Err(stopped()),
    };
    pages.report(&published, progress);
    wait_for_publication(lane, published.reads.tree_revision()).await?;
    // A lane that ended while the write waited answers it settled without committing it.
    if cancellation.is_cancelled() {
        return Err(stopped());
    }
    finish_trigrams(index).await?;
    let reads = Arc::clone(&published.reads);
    let unit_bytes_max =
        crate::validation::LexicalLaneBounds::of(index.lexical_limits()).unit_bytes_max;
    let fill = (fill_selection, unit_bytes_max, content_cache.clone());
    let syntax_files = Arc::clone(files);
    lanes
        .collection
        .run_steps(
            "write repository syntax facts",
            cancellation.clone(),
            before,
            move |token, _, capacity| async move {
                content_cache.flush_repository()?;
                reads
                    .workspace_index()
                    .syntax_in_turns(
                        &visibility,
                        (commits_max, &syntax_policy),
                        &content_cache,
                        (&syntax_files, &|| token.is_cancelled()),
                        Some(&capacity),
                    )
                    .await
            },
        )
        .await?;
    files.finish();
    let (done, total) = files.read();
    progress(IndexProgress::Files { done, total });
    progress(IndexProgress::SourceIndexed);
    let wait = (history_wait, progress);
    let warnings = fill_history(lane, &published.reads, lanes, fill, wait, &cancellation).await;
    if cancellation.is_cancelled() {
        return Err(stopped());
    }
    Ok((published, warnings))
}

/// A served sync brings its first turn and asks for a fresh one between batches.
async fn collection_batch(
    ticket: Option<&CollectionBuild>,
    first: Option<CollectionTurn>,
    cancellation: &CancellationToken,
    lane: &LexicalLane,
) -> Result<Option<CollectionTurn>, RiftError> {
    let turn = match (ticket, first) {
        (Some(ticket), None) => Some(ticket.turn(cancellation).await.ok_or_else(stopped)?),
        (_, held) => held,
    };
    lane.edits_first().await;
    Ok(turn)
}

/// Fills search rows for file versions of retained commits the served tree no longer
/// holds, in bounded batches on the blocking pool. Runs once the publication landed, so
/// a failure never fails the sync: it is logged and answered as a `HistoryUnfilled`
/// warning, and the next sync reads the versions again. A failed batch names its paths.
/// A pass that stopped before it ended names none.
async fn fill_history(
    lane: &LexicalLane,
    reads: &Arc<rift_server::ReadService>,
    lanes: &WorkerLanes,
    ((visibility, policy), unit_bytes_max, cache): (
        (rift_core::SourceVisibility, String),
        usize,
        rift_index::WorkspaceContentCache,
    ),
    (budget, progress): (Duration, &(impl Fn(IndexProgress) + Sync)),
    cancellation: &CancellationToken,
) -> Vec<SyncWarning> {
    let reads = Arc::clone(reads);
    let cancellation = cancellation.child_token();
    let _cancel = cancellation.clone().drop_guard();
    let (notice, mut waiting) = tokio::sync::mpsc::unbounded_channel();
    let fill = lanes.collection.run_steps(
        "fill repository history rows",
        cancellation,
        || async {
            lane.edits_first().await;
            Ok(None)
        },
        move |token, _, capacity| async move {
            reads
                .fill_commit_history_with_wait(
                    (&visibility, &policy),
                    (unit_bytes_max, capacity),
                    &cache,
                    (budget, |active| {
                        let _ = notice.send(if active {
                            IndexProgress::WaitingForIndexWriter
                        } else {
                            IndexProgress::IndexWriterWaitEnded
                        });
                    }),
                    &|| token.is_cancelled(),
                )
                .await
        },
    );
    let (fill, ()) = tokio::join!(fill, async {
        while let Some(event) = waiting.recv().await {
            progress(event);
        }
    });
    match fill {
        Ok(fill) => {
            rift_tracing::debug!(
                component = "index",
                operation = "index.history_fill",
                paths = fill.paths,
                unfilled = fill.unfilled.len(),
                "retained commits took history rows"
            );
            let mut paths = fill.unfilled;
            paths.sort_unstable();
            paths.dedup();
            if paths.is_empty() {
                Vec::new()
            } else {
                vec![SyncWarning {
                    kind: SyncWarningKind::HistoryUnfilled,
                    paths,
                }]
            }
        }
        Err(error) => {
            rift_tracing::warn!(
                component = "index",
                operation = "index.history_fill",
                %error,
                "the history fill stopped; the next sync tries it again"
            );
            vec![SyncWarning {
                kind: SyncWarningKind::HistoryUnfilled,
                paths: Vec::new(),
            }]
        }
    }
}

/// Hands `write` for the publication current in `state`, holding its read guard so no
/// publisher hands a newer tree's write between the read and the hand. Waits while that
/// publication is still being prepared. Answers the publication the write was handed for.
pub(super) async fn hand_current(
    state: &RwLock<IndexState>,
    lane: &LexicalLane,
    (write, files): (LexicalWrite, &Arc<FileProgress>),
    cancellation: &CancellationToken,
) -> Result<Arc<PublishedWorkspace>, RiftError> {
    let deadline = tokio::time::Instant::now() + SYNC_WRITE_TIMEOUT;
    loop {
        {
            let held = state.read().await;
            let (current, _) = held.snapshot();
            if current.preparation.is_none() {
                let handed = lane.request_counted(write, Arc::clone(&current), Arc::clone(files));
                drop(held);
                return if handed { Ok(current) } else { Err(stopped()) };
            }
        }
        tokio::select! {
            () = cancellation.cancelled() => return Err(stopped()),
            () = tokio::time::sleep_until(deadline) => {
                return Err(unavailable(
                    "sync index",
                    "the workspace preparation did not finish in one hour",
                ));
            }
            () = tokio::time::sleep(PREPARATION_POLL_INTERVAL) => {}
        }
    }
}

/// The refusal of a sync whose server stopped before the sync's write was committed.
fn stopped() -> RiftError {
    unavailable("sync index", "the server stopped")
}

async fn wait_for_publication(lane: &LexicalLane, revision: &str) -> Result<(), RiftError> {
    // The lane can write several bounded transactions. An explicit sync waits longer
    // than a read, while still returning if a stopped lane owes an answer.
    tokio::time::timeout(
        SYNC_WRITE_TIMEOUT,
        lane.write_finished(revision, "sync index"),
    )
    .await
    .map_err(|_| unavailable("sync index", "the lexical write did not finish in one hour"))?
}

async fn finish_trigrams(index: &rift_search::SearchIndex) -> Result<(), RiftError> {
    let finish = async {
        loop {
            let batch = index.index_trigrams().await?;
            if batch.pending() == 0 {
                return Ok(());
            }
            if batch.indexed() == 0 {
                return Err(unavailable(
                    "sync index",
                    "source text indexing stopped with rows pending",
                ));
            }
        }
    };
    tokio::time::timeout(SYNC_WRITE_TIMEOUT, finish)
        .await
        .map_err(|_| {
            unavailable(
                "sync index",
                "source text indexing did not finish in one hour",
            )
        })?
}

#[cfg(test)]
mod tests {
    use rift_history::fixture::{commit_settled, git, init};

    use rift_protocol::configuration::SERVER_MEMORY_DEFAULT;

    use super::*;
    use crate::index_management::{SyncRun, sync, sync_in};

    /// `src/cedar.rs` as a linked worktree changes it.
    const CHANGED: &str =
        "pub fn cedar() -> u8 {\n    maple()\n}\n\npub fn maple() -> u8 {\n    3\n}\n";

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// A main worktree of thirteen source files, one of which uses another, and two linked
    /// worktrees beside it that hold the same files.
    fn repository() -> TestResult<(tempfile::TempDir, PathBuf, [PathBuf; 2])> {
        let folder = tempfile::tempdir()?;
        let parent = std::fs::canonicalize(folder.path())?;
        let main = parent.join("main");
        std::fs::create_dir_all(main.join("src"))?;
        crate::server::hermetic_workspace(&main, "")?;
        let alone: Vec<String> = (0..10).map(|number| format!("alone{number}")).collect();
        let mut modules = String::from("pub mod cedar;\npub mod birch;\n");
        for name in &alone {
            modules.push_str("pub mod ");
            modules.push_str(name);
            modules.push_str(";\n");
        }
        let mut files = vec![
            (".gitignore".to_owned(), ".rift/\n".to_owned()),
            (
                "Cargo.toml".to_owned(),
                "[package]\nname = \"grove\"\nversion = \"0.1.0\"\nedition = \"2024\"\n".to_owned(),
            ),
            ("src/lib.rs".to_owned(), modules),
            (
                "src/cedar.rs".to_owned(),
                "pub fn cedar() -> u8 {\n    1\n}\n".to_owned(),
            ),
            (
                "src/birch.rs".to_owned(),
                "use crate::cedar::cedar;\n\npub fn birch() -> u8 {\n    cedar()\n}\n".to_owned(),
            ),
        ];
        files.extend(alone.iter().map(|name| {
            (
                format!("src/{name}.rs"),
                format!(
                    "fn leaf() -> u8 {{\n    2\n}}\n\npub fn {name}() -> u8 {{\n    leaf()\n}}\n"
                ),
            )
        }));
        for (path, text) in &files {
            std::fs::write(main.join(path), text)?;
        }
        let mut paths: Vec<String> = files.into_iter().map(|(path, _)| path).collect();
        paths.push("rift.toml".to_owned());
        init(&main);
        commit_settled(&main, "plant the grove", &paths);
        let linked = ["agent-a", "agent-b"].map(|name| parent.join(name));
        for worktree in &linked {
            let path = worktree.to_str().ok_or("temporary path is UTF-8")?;
            git(&main, &["worktree", "add", "-q", "--detach", path, "HEAD"]);
            // Settled as in the main worktree, so each clean file names its blob.
            let settled = std::time::SystemTime::now() - Duration::from_secs(60);
            for path in &paths {
                std::fs::File::options()
                    .write(true)
                    .open(worktree.join(path))?
                    .set_modified(settled)?;
            }
            git(worktree, &["update-index", "--refresh"]);
        }
        Ok((folder, main, linked))
    }

    /// A one-shot build of `root` over `main`, or over nothing, and what it published.
    async fn built(
        root: &Path,
        main: Option<&MainIndex>,
    ) -> TestResult<(AssembledServer, Arc<PublishedWorkspace>)> {
        let mut assembled = assembled_once(
            root,
            None,
            BuildCheckout::Unversioned,
            main,
            RiftMcp::startup_configuration(root).await?,
        )
        .await?;
        assembled.context.lexical = None;
        prepare_initial_workspace(&assembled.context).await?;
        let published = Arc::clone(&assembled.server.published.read().await.current);
        assert!(published.preparation.is_none(), "the build finished");
        Ok((assembled, published))
    }

    #[tokio::test]
    async fn startup_memory_applies_to_the_linked_publication_and_history() -> TestResult {
        use crate::validation::ConfigurationState;

        let (_folder, main, [linked, _]) = repository()?;
        crate::server::hermetic_workspace(&main, "[server.limits]\nmemory = '512mb'\n")?;
        let expected = ConfigurationState::accept(&main);
        let (assembled, _) = built(&main, None).await?;
        let base = MainIndex::published_by(&assembled.server, main).ok_or("main index")?;
        let (served, published) = built(&linked, Some(&base)).await?;
        assert_eq!(served.server.lanes.memory.limit(), 512 << 20);
        assert_eq!(
            published.reads.workspace_index().limits(),
            expected.index_limits(WorkspaceIndexLimits::default())?
        );
        assert_eq!(
            crate::history::store_revision("test", &published.configuration),
            crate::history::store_revision("test", &expected)
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_memory_survives_reload_for_live_and_commit_reads() -> TestResult {
        use crate::validation::{ConfigurationState, RebuildRequest, WorkspaceCandidate};

        let (_folder, main, _) = repository()?;
        let (assembled, current) = built(&main, None).await?;
        let key = |state: &ConfigurationState| crate::history::store_revision("test", state);
        let original = key(&current.configuration);
        crate::server::hermetic_workspace(&main, "[server.limits]\nmemory = '512mb'\n")?;
        let restarted = ConfigurationState::accept(&main);
        assert_ne!(original, key(&restarted));
        let commit = assembled
            .server
            .commit_publication()
            .await
            .expect("commit policy");
        let request = RebuildRequest {
            previous: Some(Arc::clone(&current)),
            ..RebuildRequest::initial(1)
        };
        let WorkspaceCandidate::Stable { published, .. } =
            crate::validation::build_workspace_candidate(
                &main,
                WorkspaceIndexLimits::default(),
                &request,
            )?
        else {
            return Err("live publication".into());
        };
        for publication in [&commit, &published] {
            assert_eq!(publication.configuration.file_state, restarted.file_state);
            assert_eq!(key(&publication.configuration), original);
            assert_eq!(
                publication.reads.workspace_index().limits(),
                current.reads.workspace_index().limits()
            );
        }
        Ok(())
    }

    /// Every use `published` states, each with its file and its target.
    fn uses(published: &PublishedWorkspace) -> Vec<String> {
        let index = published.reads.workspace_index();
        let mut rows: Vec<String> = index
            .static_uses()
            .map(|used| format!("{used:?}"))
            .collect();
        rows.sort_unstable();
        rows
    }

    /// What a sync of the files of `root`, committed as a repository of their own, counts.
    async fn counts_alone(root: &Path) -> TestResult<(u64, u64, u64)> {
        let folder = tempfile::tempdir()?;
        let alone = std::fs::canonicalize(folder.path())?;
        std::fs::create_dir(alone.join("src"))?;
        let mut paths = Vec::new();
        for directory in ["", "src"] {
            for entry in std::fs::read_dir(root.join(directory))? {
                let entry = entry?;
                if entry.file_type()?.is_file() && entry.file_name() != ".git" {
                    let path = Path::new(directory).join(entry.file_name());
                    std::fs::copy(entry.path(), alone.join(&path))?;
                    paths.push(path);
                }
            }
        }
        init(&alone);
        commit_settled(&alone, "plant the grove", &paths);
        let selection = (SyncMode::Initial, None);
        let synced = sync(&alone, BuildCheckout::Unversioned, selection, &|_| {}).await?;
        Ok((synced.counts.symbols, synced.counts.edges, synced.pages))
    }

    /// A linked worktree with one changed file is laid over the main worktree's index: it
    /// resolves the changed file and none of those that have nothing to do with it, and it
    /// answers what a build of all its files answers.
    #[tokio::test]
    async fn a_worktree_with_one_changed_file_resolves_only_what_it_touches() -> TestResult {
        let (_folder, main, [linked, other]) = repository()?;
        std::fs::write(linked.join("src/cedar.rs"), CHANGED)?;
        let mut run = RunState::over(vec![other]);
        assert_eq!(
            run.ready_for(&linked, SERVER_MEMORY_DEFAULT, &|_| {})
                .await?,
            None
        );
        let base = run.main.as_ref().ok_or("the main index is held")?;
        assert_eq!(base.root, main);
        let (_, layered) = built(&linked, Some(base)).await?;
        let (_, whole) = built(&linked, None).await?;

        let resolved = layered
            .reads
            .workspace_index()
            .invalidated()
            .ok_or("the worktree lies over the main worktree's index")?;
        assert!(resolved.contains("src/cedar.rs"), "{resolved:?}");
        assert!(
            !resolved
                .iter()
                .any(|path| path.as_str().starts_with("src/alone")),
            "{resolved:?}"
        );
        assert!(whole.reads.workspace_index().base().is_none());

        let expected = uses(&whole);
        assert!(
            expected.iter().any(|used| used.contains("maple")),
            "the changed file states a use of its own: {expected:#?}"
        );
        assert_eq!(uses(&layered), expected);
        let [layered, whole] = [&layered, &whole].map(|built| IndexCounts::capture(&built.reads));
        assert_eq!(
            (layered.symbols, layered.edges),
            (whole.symbols, whole.edges)
        );
        Ok(())
    }

    /// The main worktree's own sync leaves its index to the run, and a linked worktree synced
    /// after it, the last one of the run, lies over that index and counts as a repository of
    /// the same files. A folder outside the repository lets go of the index.
    #[tokio::test]
    async fn the_main_worktrees_own_sync_serves_the_worktree_after_it() -> TestResult {
        let (folder, main, [linked, _]) = repository()?;
        std::fs::write(linked.join("src/cedar.rs"), CHANGED)?;
        let run = SyncRun::over(vec![main.clone(), linked.clone()]);
        let (checkout, selection) = (BuildCheckout::Unversioned, (SyncMode::Initial, None));
        sync_in(&run, &main, checkout, selection, &|_| {}).await?;
        let (main_base, _) = {
            let state = run.state.lock().await;
            let held = state.main.as_ref().ok_or("the main index is held")?;
            let base = held.peers.published_beside(&linked).await;
            base.ok_or("the main worktree publishes its index")?
        };
        let synced = sync_in(&run, &linked, checkout, selection, &|_| {}).await?;
        assert_eq!(
            (synced.counts.symbols, synced.counts.edges, synced.pages),
            counts_alone(&linked).await?
        );

        let mut state = run.state.lock().await;
        assert_eq!(
            state
                .ready_for(&linked, SERVER_MEMORY_DEFAULT, &|_| {})
                .await?,
            None
        );
        let (_, layered) = built(&linked, state.main.as_ref()).await?;
        let base = layered.reads.workspace_index().base();
        assert!(
            Arc::ptr_eq(
                base.ok_or("the worktree lies over a base")?.index(),
                main_base.index()
            ),
            "the main worktree is not built again"
        );
        state
            .ready_for(folder.path(), SERVER_MEMORY_DEFAULT, &|_| {})
            .await?;
        assert!(state.main.is_none());
        Ok(())
    }

    /// One linked worktree alone builds its own index and no index of the main worktree, and
    /// counts as a repository of the same files.
    #[tokio::test]
    async fn a_worktree_synced_alone_builds_no_main_index() -> TestResult {
        let (_folder, main, [linked, _]) = repository()?;
        std::fs::write(linked.join("src/cedar.rs"), CHANGED)?;
        let run = SyncRun::over(vec![linked.clone()]);
        let (checkout, selection) = (BuildCheckout::Unversioned, (SyncMode::Initial, None));
        let synced = sync_in(&run, &linked, checkout, selection, &|_| {}).await?;
        assert!(run.state.lock().await.main.is_none());
        assert!(!main.join(".rift").exists());
        assert_eq!(
            (synced.counts.symbols, synced.counts.edges, synced.pages),
            counts_alone(&linked).await?
        );
        Ok(())
    }

    /// A main worktree whose configuration is refused fails no sync of a linked worktree.
    #[tokio::test]
    async fn a_worktree_of_a_refused_main_worktree_derives_every_file() -> TestResult {
        let (_folder, main, [linked, other]) = repository()?;
        std::fs::write(main.join("rift.toml"), "[server\n")?;
        let mut run = RunState::over(vec![other]);
        run.ready_for(&linked, SERVER_MEMORY_DEFAULT, &|_| {})
            .await?;
        assert!(run.main.is_none());
        let (_, whole) = built(&linked, run.main.as_ref()).await?;
        assert!(whole.reads.workspace_index().base().is_none());
        assert!(!uses(&whole).is_empty());
        Ok(())
    }
}
