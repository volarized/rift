//! One-shot workspace preparation through the server's publication and lexical lane.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rift_error::RiftError;
use rift_index::WorkspaceIndexLimits;
use rift_protocol::identity::SymbolNamespace;

use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use super::{AssembleOptions, BlockingExecutor, RiftMcp, absolute_root};
use crate::index_management::{
    IndexCounts, IndexProgress, SyncMode, SyncResult, SyncWarning, accept_revisions, sync_warnings,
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
/// while the preparation runs.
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
    let edges = u64::try_from(published.reads.edges().edges().count()).unwrap_or(u64::MAX);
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
    mode: SyncMode,
    max_revisions: u64,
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
            blocking: None,
            one_shot: true,
        },
    )
    .await?;
    let lane = assembled.server.lexical.clone();
    assembled.context.lexical = None;
    let counted = Arc::new(std::sync::Mutex::new(Counted::default()));
    let watch = watch_published(&assembled.server.published, &counted);
    prepare_initial_workspace(&assembled.context).await?;
    drop(watch);
    let (published, _) = assembled.server.published.read().await.snapshot();
    if published.preparation.is_some() {
        return Err(unavailable(
            "sync index",
            "workspace preparation did not finish",
        ));
    }
    count_published(&published, &counted);
    progress(IndexProgress::SourcePrepared);
    let index = assembled.server.search_index_handle();
    // The pages count lands before the step reaches `progress`, which draws the finished
    // docs line from it.
    let report = |step| {
        if let IndexProgress::DocumentationWritten { pages } = step {
            crate::metrics::INDEX_PAGES.add(pages);
        }
        progress(step);
    };
    let (pages, published) = write_publication(
        &published,
        (
            &assembled.context.blocking,
            assembled.context.validation.cancellation.clone(),
        ),
        (&lane, &index),
        (mode, max_revisions),
        None,
        &report,
    )
    .await?;
    Ok((
        IndexCounts::capture(&published.reads),
        pages,
        sync_warnings(&published.reads),
    ))
}

impl RiftMcp {
    /// Runs a sync in this serving process over the publication it serves: waits for its
    /// preparation, commits the publication's rows in `mode`, and catches the source text
    /// index up. The history lane runs one pass bounded to `max_revisions` commits in total
    /// alongside, and the answer names the selected revisions its store holds after it.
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
        mode: SyncMode,
        max_revisions: u64,
        progress: &(impl Fn(IndexProgress) + Sync),
    ) -> Result<SyncResult, RiftError> {
        accept_revisions(max_revisions)?;
        let root = self.root.clone();
        let _sync_lock =
            tokio::task::spawn_blocking(move || crate::index_management::claim_sync(&root))
                .await
                .map_err(|error| unavailable("prepare index sync", error))??;
        let cancellation = self.validation.cancellation.clone();
        let published = self.prepared("sync index").await?;
        progress(IndexProgress::SourcePrepared);
        let lane = &self.lexical;
        let index = self.search_index_handle();
        let history = async {
            match &self.history {
                Some(history) => {
                    history
                        .sync_bounded(max_revisions, mode == SyncMode::Full)
                        .await
                }
                None => Ok(0),
            }
        };
        let (written, revisions) = tokio::join!(
            write_publication(
                &published,
                (&self.blocking, cancellation),
                (lane, &index),
                (mode, max_revisions),
                Some(&*self.published),
                progress,
            ),
            history
        );
        let (pages, published) = written?;
        Ok(SyncResult {
            counts: IndexCounts::capture(&published.reads),
            revisions_written: revisions?,
            pages,
            warnings: sync_warnings(&published.reads),
        })
    }

    /// The publication once the server's workspace preparation finished, waiting at most
    /// one hour; `operation` names the waiting command in the refusal.
    async fn prepared(
        &self,
        operation: &'static str,
    ) -> Result<Arc<PublishedWorkspace>, RiftError> {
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
        let repository = tokio::task::spawn_blocking(move || {
            rift_index::WorkspaceContentCache::compact_repository(&root)
        })
        .await
        .map_err(|error| unavailable("compact index", error))??;
        self.search_index_handle().compact(progress).await?;
        Ok(repository)
    }
}

/// Seeds the repository generations of the selected revisions from `published`, commits a
/// publication's rows through `lane` in `mode`, seeds the syntax facts, and catches
/// `index`'s source text up. Answers the documentation pages the committed publication
/// holds, and that publication.
///
/// With `current`, the publication a serving process publishes into, the write goes to
/// the publication current when it is handed, under the read guard every publisher hands
/// its own write under, so the lane runs the writes in publication order. Without it, the
/// one-shot sync's `published` is the only publication.
async fn write_publication(
    published: &Arc<PublishedWorkspace>,
    (blocking, cancellation): (&BlockingExecutor, CancellationToken),
    (lane, index): (&LexicalLane, &Arc<rift_search::SearchIndex>),
    (mode, max_revisions): (SyncMode, u64),
    current: Option<&RwLock<IndexState>>,
    progress: &(impl Fn(IndexProgress) + Sync),
) -> Result<(u64, Arc<PublishedWorkspace>), RiftError> {
    let content_cache = blocking.content_cache();
    let commits_max = usize::try_from(max_revisions).unwrap_or(usize::MAX);
    let visibility = published.configuration.source_visibility();
    let derivation = crate::validation::derivation_revision(
        &rift_analysis::analyzer_digest(),
        &published.configuration,
    );
    let seed_cache = content_cache.clone();
    let seed_reads = Arc::clone(&published.reads);
    let seed_visibility = visibility.clone();
    let fill_policy = derivation.clone();
    blocking
        .run_with_cancellation(
            "seed repository generations",
            cancellation.clone(),
            move |token| {
                seed_reads.seed_repository_generations(
                    &seed_visibility,
                    commits_max,
                    &derivation,
                    &seed_cache,
                    &|| token.is_cancelled(),
                )
            },
        )
        .await?;
    let write = match mode {
        SyncMode::Initial => LexicalWrite::Whole,
        SyncMode::Full => LexicalWrite::Refresh,
    };
    let published = match current {
        Some(state) => hand_current(state, lane, write, &cancellation).await?,
        None if lane.request(write, Arc::clone(published)) => Arc::clone(published),
        None => return Err(stopped()),
    };
    let revision = published.reads.tree_revision().to_owned();
    wait_for_publication(lane, &revision).await?;
    // A lane that ended while the write waited answers it settled without committing it.
    if cancellation.is_cancelled() {
        return Err(stopped());
    }
    let pages = u64::try_from(
        published
            .reads
            .documentation_snapshot()
            .index()
            .sources
            .len(),
    )
    .unwrap_or(u64::MAX);
    progress(IndexProgress::DocumentationWritten { pages });
    finish_trigrams(index).await?;
    let reads = Arc::clone(&published.reads);
    let unit_bytes_max =
        crate::validation::LexicalLaneBounds::of(index.lexical_limits()).unit_bytes_max;
    let fill_cache = content_cache.clone();
    let fill_cancellation = cancellation.clone();
    blocking
        .run_with_cancellation(
            "write repository syntax facts",
            cancellation,
            move |token| {
                content_cache.flush_repository()?;
                reads.seed_repository_syntax(&visibility, commits_max, &content_cache, &|| {
                    token.is_cancelled()
                })
            },
        )
        .await?;
    let reads = Arc::clone(&published.reads);
    let fill = blocking
        .run_on_blocking_thread(
            "fill repository history rows",
            fill_cancellation,
            move |token, workers| {
                reads.fill_commit_history(
                    &fill_policy,
                    (unit_bytes_max, Some(workers)),
                    &fill_cache,
                    &|| token.is_cancelled(),
                )
            },
        )
        .await?;
    rift_tracing::debug!(
        component = "index",
        operation = "index.history_fill",
        commits = fill.commits,
        paths = fill.paths,
        "retained commits took history rows"
    );
    progress(IndexProgress::SourceIndexed);
    Ok((pages, published))
}

/// Hands `write` for the publication current in `state`, holding its read guard so no
/// publisher hands a newer tree's write between the read and the hand. Waits while that
/// publication is still being prepared. Answers the publication the write was handed for.
pub(super) async fn hand_current(
    state: &RwLock<IndexState>,
    lane: &LexicalLane,
    write: LexicalWrite,
    cancellation: &CancellationToken,
) -> Result<Arc<PublishedWorkspace>, RiftError> {
    let deadline = tokio::time::Instant::now() + SYNC_WRITE_TIMEOUT;
    loop {
        {
            let held = state.read().await;
            let (current, _) = held.snapshot();
            if current.preparation.is_none() {
                let handed = lane.request(write, Arc::clone(&current));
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
