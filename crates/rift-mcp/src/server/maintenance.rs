//! One-shot workspace preparation through the server's publication and lexical lane.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rift_error::RiftError;
use rift_index::WorkspaceIndexLimits;
use rift_protocol::identity::SymbolOwner;

use super::{AssembleOptions, RiftMcp, absolute_root};
use crate::index_management::{IndexCounts, IndexProgress, SyncMode, unavailable};
use crate::validation::{
    LexicalCommitState, LexicalLane, LexicalWrite, prepare_initial_workspace, unwatched,
};
use crate::{BuildCheckout, WorkspaceStorage};

const SYNC_WRITE_TIMEOUT: Duration = Duration::from_secs(3_600);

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
            owner: SymbolOwner::Local,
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
    prepare_initial_workspace(&assembled.context).await?;
    let (published, _) = assembled.server.published.read().await.snapshot();
    if published.preparation.is_some() {
        return Err(unavailable(
            "sync index",
            "workspace preparation did not finish",
        ));
    }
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
