//! One-shot workspace preparation through the server's publication and lexical lane.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rift_error::RiftError;
use rift_index::WorkspaceIndexLimits;
use rift_protocol::identity::SymbolNamespace;

use super::{AssembleOptions, RiftMcp, absolute_root};
use crate::index_management::{IndexCounts, IndexProgress, SyncMode, unavailable};
use crate::validation::{
    LexicalCommitState, LexicalLane, LexicalWrite, prepare_initial_workspace, unwatched,
};
use crate::{BuildCheckout, WorkspaceStorage};

const SYNC_WRITE_TIMEOUT: Duration = Duration::from_secs(3_600);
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
) -> Result<IndexCounts, RiftError> {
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
    let lane = assembled
        .context
        .lexical
        .take()
        .ok_or_else(|| unavailable("sync index", "the index database did not open"))?;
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
    let content_cache = assembled.context.blocking.content_cache();
    let commits_max = usize::try_from(max_revisions).unwrap_or(usize::MAX);
    let visibility = published.configuration.source_visibility();
    let derivation = crate::validation::derivation_revision(
        &rift_analysis::analyzer_digest(),
        &published.configuration,
    );
    let cancellation = assembled.context.validation.cancellation.clone();
    let seed_cache = content_cache.clone();
    let seed_reads = Arc::clone(&published.reads);
    let seed_visibility = visibility.clone();
    assembled
        .context
        .blocking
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
    let revision = published.reads.tree_revision().to_owned();
    lane.request(write, Arc::clone(&published));
    wait_for_publication(&lane, &revision).await?;
    let pages = published
        .reads
        .documentation_snapshot()
        .index()
        .sources
        .len();
    crate::metrics::INDEX_PAGES.add(u64::try_from(pages).unwrap_or(u64::MAX));
    progress(IndexProgress::DocumentationWritten);
    let index = assembled
        .server
        .search_index_handle()
        .ok_or_else(|| unavailable("sync index", "the source index did not open"))?;
    finish_trigrams(&index).await?;
    let reads = Arc::clone(&published.reads);
    assembled
        .context
        .blocking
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
    progress(IndexProgress::SourceIndexed);
    Ok(IndexCounts::capture(&published.reads))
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
