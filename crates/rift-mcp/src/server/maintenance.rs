//! One-shot workspace preparation through the server's publication and lexical lane.

use std::convert::Infallible;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rift_error::RiftError;
use rift_index::{FileProgress, WorkspaceIndexLimits};
use rift_protocol::identity::SymbolNamespace;

use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use super::{AssembleOptions, RiftMcp, absolute_root};
use crate::blocking::WorkerLanes;
use crate::collection_gate::{CollectionBuild, CollectionTurn};
use crate::index_management::{
    IndexCounts, IndexProgress, SyncMode, SyncResult, SyncWarning, SyncWarningKind, sync_warnings,
    unavailable,
};
use crate::validation::{
    IndexState, LexicalCommitState, LexicalLane, LexicalWrite, PublishedWorkspace,
    prepare_initial_workspace, unwatched,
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
/// The step names the pages of the sync's own publication: the publication of the pages
/// its preparation read ahead of the sources, or the publication the sync hands its write
/// for, whichever comes first. A sync that fails before either reports no step.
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
        let pages = u64::try_from(sources).unwrap_or(u64::MAX);
        if self.reported.set(pages).is_ok() {
            progress(IndexProgress::DocumentationWritten { pages });
        }
    }

    /// The pages the sync reported, or none before it reported.
    pub(super) fn pages(&self) -> Option<u64> {
        self.reported.get().copied()
    }
}

/// Reports the pages once the publication in `state` holds the pages a preparation read
/// ahead of the sources, read every [`COUNT_INTERVAL`] beside the source step. Only a sync
/// that runs its own preparation watches: a served sync's publication holds no such pages.
async fn watch_pages(
    state: &RwLock<IndexState>,
    report: &PagesReport,
    progress: &(impl Fn(IndexProgress) + Sync),
) -> Infallible {
    let mut ticks = tokio::time::interval(COUNT_INTERVAL);
    loop {
        ticks.tick().await;
        let (current, _) = state.read().await.snapshot();
        if current.reads.documentation_phase() == rift_index::DocumentationPhase::Pages {
            report.report(&current, progress);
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

pub(crate) async fn sync_workspace(
    root: &Path,
    storage: WorkspaceStorage,
    checkout: BuildCheckout,
    (mode, max_revisions): (SyncMode, Option<u64>),
    progress: &(impl Fn(IndexProgress) + Sync),
) -> Result<(IndexCounts, u64, Vec<SyncWarning>), RiftError> {
    let mut assembled = RiftMcp::assemble_with_executor(
        absolute_root(root)?,
        WorkspaceIndexLimits::default(),
        unwatched,
        LexicalLane::spawn,
        AssembleOptions {
            owner: SymbolNamespace::Local,
            storage: Some(storage),
            checkout,
            history_gate: None,
            lanes: None,
            one_shot: true,
            peers: None,
        },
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
        prepare_initial_workspace(&assembled.context).await?;
        drop(watch);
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
            (mode, max_revisions),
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
        let root = self.root.clone();
        let _sync_lock =
            tokio::task::spawn_blocking(move || crate::index_management::claim_sync(&root))
                .await
                .map_err(|error| unavailable("prepare index sync", error))??;
        let cancellation = self.validation.cancellation.clone();
        let lane = &self.lexical;
        let writing = OnceLock::new();
        let pages = PagesReport::default();
        let work = async {
            let published = self.prepared("sync index").await?;
            let mut admission = Admission {
                ticket,
                cancellation: cancellation.clone(),
                held: None,
            };
            admission.held = Some(admission.admit().await?);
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
                    (mode, max_revisions),
                    Some(&*self.published),
                    (&pages, progress),
                    Some(&mut admission),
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
        let configuration_matches = configuration == published.configuration.fingerprint;
        if tree.is_current() && configuration_matches {
            return Some((published.epoch, IndexCounts::capture(&published.reads)));
        }
        if published.epoch == self.validation.observed_epoch() {
            let asked = self
                .request_rebuild(
                    &published,
                    tree.changes(),
                    configuration_matches,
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

    /// Compacts the shared repository index and this server's workspace index once the
    /// preparation finished. The compaction holds no publication lock: its merges and its
    /// checkpoint run in one write through the index's one writer, so a rebuild that ends
    /// meanwhile publishes at once, and its lexical commit, which takes the same writer,
    /// waits until the compaction ends. Reads answer from the publication throughout.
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
        let root = self.root.clone();
        let (steps, mut received) = tokio::sync::mpsc::unbounded_channel();
        let work = tokio::task::spawn_blocking(move || {
            rift_index::WorkspaceContentCache::compact_repository_with_progress(&root, &|step| {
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
    (mode, max_revisions): (SyncMode, Option<u64>),
    current: Option<&RwLock<IndexState>>,
    (pages, progress): (&PagesReport, &(impl Fn(IndexProgress) + Sync)),
    mut admission: Option<&mut Admission<'_>>,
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
    let fill_policy = derivation.clone();
    let syntax_policy = derivation.clone();
    let seed_files = Arc::clone(files);
    let turn = match admission.as_deref_mut() {
        Some(admission) => Some(admission.admit().await?),
        None => None,
    };
    lanes
        .collection
        .run_with_cancellation(
            "seed repository generations",
            cancellation.clone(),
            move |token| {
                seed_reads.seed_repository_generations(
                    &seed_visibility,
                    commits_max,
                    &derivation,
                    &seed_cache,
                    (&seed_files, &|| token.is_cancelled()),
                )
            },
        )
        .await?;
    drop(turn);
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
    let revision = published.reads.tree_revision().to_owned();
    wait_for_publication(lane, &revision).await?;
    // A lane that ended while the write waited answers it settled without committing it.
    if cancellation.is_cancelled() {
        return Err(stopped());
    }
    finish_trigrams(index).await?;
    let reads = Arc::clone(&published.reads);
    let unit_bytes_max =
        crate::validation::LexicalLaneBounds::of(index.lexical_limits()).unit_bytes_max;
    let fill_cache = content_cache.clone();
    let fill_cancellation = cancellation.clone();
    let syntax_files = Arc::clone(files);
    let turn = match admission {
        Some(admission) => Some(admission.admit().await?),
        None => None,
    };
    lanes
        .collection
        .run_with_cancellation(
            "write repository syntax facts",
            cancellation,
            move |token| {
                content_cache.flush_repository()?;
                reads.seed_repository_syntax(
                    &visibility,
                    (commits_max, &syntax_policy),
                    &content_cache,
                    (&syntax_files, &|| token.is_cancelled()),
                )
            },
        )
        .await?;
    drop(turn);
    files.finish();
    let (done, total) = files.read();
    progress(IndexProgress::Files { done, total });
    progress(IndexProgress::SourceIndexed);
    let warnings = fill_history(
        &published.reads,
        lanes,
        (fill_policy, unit_bytes_max, fill_cache),
        fill_cancellation,
    )
    .await;
    Ok((published, warnings))
}

/// A served sync's turns of the collection lane: its ticket asks for each, and the first
/// one is taken before the sync reports its first step, so the sync is queued until then.
struct Admission<'ticket> {
    ticket: &'ticket CollectionBuild,
    cancellation: CancellationToken,
    /// The turn taken ahead for the next collection run.
    held: Option<CollectionTurn>,
}

impl Admission<'_> {
    /// Takes the next turn for this sync, or the one already taken, and answers it for the
    /// collection run it covers.
    async fn admit(&mut self) -> Result<CollectionTurn, RiftError> {
        if let Some(turn) = self.held.take() {
            return Ok(turn);
        }
        self.ticket
            .turn(&self.cancellation)
            .await
            .ok_or_else(stopped)
    }
}

/// Fills search rows for file versions of retained commits the served tree no longer
/// holds, in bounded batches on the blocking pool. Runs once the publication landed, so
/// a failure never fails the sync: it is logged and answered as a `HistoryUnfilled`
/// warning, and the next sync reads the versions again. A failed batch names its paths.
/// A pass that stopped before it ended names none.
async fn fill_history(
    reads: &Arc<rift_server::ReadService>,
    lanes: &WorkerLanes,
    (policy, unit_bytes_max, cache): (String, usize, rift_index::WorkspaceContentCache),
    cancellation: CancellationToken,
) -> Vec<SyncWarning> {
    let reads = Arc::clone(reads);
    let fill = lanes
        .collection
        .run_on_blocking_thread(
            "fill repository history rows",
            cancellation,
            move |token, workers| {
                reads.fill_commit_history(&policy, (unit_bytes_max, Some(workers)), &cache, &|| {
                    token.is_cancelled()
                })
            },
        )
        .await;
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
    let wait = async {
        loop {
            let landed = lane.landed();
            match lane.commit_report(revision).state {
                LexicalCommitState::Settled => return Ok(()),
                LexicalCommitState::Owed { cause } => {
                    return Err(unavailable("sync index", cause));
                }
                LexicalCommitState::Committing => landed.await,
            }
        }
    };
    // The lane can write several bounded transactions. An explicit sync waits longer
    // than a read, while still returning if a stopped lane owes an answer.
    tokio::time::timeout(SYNC_WRITE_TIMEOUT, wait)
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
