//! Workspace index operations used by the CLI.

mod history;
mod state;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rift_error::{RiftError, errors};
use rift_protocol::configuration::HISTORY_REVISIONS_MAX;
use tokio_util::sync::CancellationToken;

pub(crate) use state::write_counts;
pub use state::{IndexInfo, WorkspaceIndexInfo, info, served_info};

use crate::{BuildCheckout, WorkspaceStorage};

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
    /// Source analysis and the map are ready.
    SourcePrepared,
    /// The source and documentation rows are committed.
    DocumentationWritten,
    /// The source text trigram index caught up to the published file rows.
    SourceIndexed,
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
    pub(crate) fn capture(reads: &rift_server::ReadService) -> Self {
        Self {
            revision: reads.tree_revision().to_owned(),
            symbols: u64::try_from(reads.symbol_count()).unwrap_or(u64::MAX),
            edges: u64::try_from(reads.edges().edges().count()).unwrap_or(u64::MAX),
        }
    }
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
}

/// Builds the workspace index and analyzes the selected Git revisions in one pass.
///
/// # Errors
/// Reports refused configuration, concurrent writers, or a failed publication or history write.
///
/// # Cancel safety
/// Dropping the future cancels the history analysis between paths. The task keeps the sync
/// lock until it exits, and a later sync resumes from committed transactions.
pub async fn sync(
    root: &Path,
    checkout: BuildCheckout,
    mode: SyncMode,
    max_revisions: u64,
    progress: &(impl Fn(IndexProgress) + Sync),
) -> Result<SyncResult, RiftError> {
    accept_revisions(max_revisions)?;
    let launch_root = root.to_path_buf();
    let (directory, sync_lock, guard, configuration) = tokio::task::spawn_blocking(move || {
        let directory = state::state_directory(&launch_root)?;
        let configuration = crate::validation::ConfigurationState::accept(&launch_root);
        if let Err(error) = &configuration.accepted {
            return Err((**error).clone());
        }
        let sync_lock = Arc::new(state::SyncLock::claim(&directory)?);
        let guard = Arc::new(crate::claim(&launch_root)?);
        Ok::<_, RiftError>((directory, sync_lock, guard, configuration))
    })
    .await
    .map_err(|error| unavailable("prepare index sync", error))??;
    let storage = WorkspaceStorage::open_elected(root, guard).await?;
    let history_root = root.to_path_buf();
    let history_lock = Arc::clone(&sync_lock);
    let cancellation = CancellationToken::new();
    let _cancel = cancellation.clone().drop_guard();
    let history = tokio::task::spawn_blocking(move || {
        let _lock = history_lock;
        history::sync(
            &history_root,
            &directory,
            &configuration,
            mode,
            max_revisions,
            &cancellation,
        )
    });
    let (counts, revisions_written) = tokio::join!(
        crate::server::maintenance::sync_workspace(
            root,
            storage.clone(),
            checkout,
            mode,
            max_revisions,
            progress
        ),
        history
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let index_shutdown = match storage.database() {
        Some(database) => database.shutdown(deadline).await,
        None => Ok(()),
    };
    let logs_shutdown = crate::http::close_logs(storage.logs().as_deref(), deadline).await;
    drop(storage);
    let (counts, pages) = counts?;
    index_shutdown.and(logs_shutdown)?;
    let revisions_written =
        revisions_written.map_err(|error| unavailable("sync index history", error))??;
    drop(sync_lock);
    Ok(SyncResult {
        counts,
        revisions_written,
        pages,
    })
}

/// Starts a detached one-shot sync and returns its process ID.
///
/// # Errors
/// Reports invalid revision limits, a held workspace election, or a failed launch.
pub fn spawn_sync(root: &Path, mode: SyncMode, max_revisions: u64) -> Result<u32, RiftError> {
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
    if crate::election_claim_blocked(&directory) {
        return errors::mcp::election_already_serving().fail();
    }
    state::spawn(root, &directory, mode.argument(), max_revisions)
}

/// Claims the workspace's sync lock for a sync this process runs, so `rift index info`
/// reads the workspace as syncing until the lock drops.
///
/// # Errors
/// Reports another sync holding the lock or an unreadable state directory.
pub(crate) fn claim_sync(root: &Path) -> Result<state::SyncLock, RiftError> {
    state::SyncLock::claim(&state::state_directory(root)?)
}

/// What a prune removed, and the size of the history stores it visited before and after.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Git revisions removed.
    pub revisions: usize,
    /// Bytes of the visited history store files before the prune.
    pub bytes_before: u64,
    /// Bytes of the same files after it.
    pub bytes_after: u64,
    /// Bytes the visited history stores keep on their freelists after the prune: space a
    /// compaction returns to the file system.
    pub free_bytes: u64,
}

/// Removes stored Git revisions outside the requested windows.
///
/// # Errors
/// Reports a refused repository or configuration, a held history writer, or a failed trim.
pub fn prune(root: &Path, only_worktrees: bool, revisions: u64) -> Result<Pruned, RiftError> {
    accept_revisions(revisions)?;
    history::prune(root, only_worktrees, revisions)
}

/// Compacts the repository index of a Git workspace, or merges an unversioned workspace's
/// full-text index segments, and checkpoints the write-ahead log. Answers whether it
/// compacted the repository index.
///
/// # Errors
/// Reports a missing index, a held workspace election, or a database failure.
pub async fn compact(root: &Path) -> Result<bool, RiftError> {
    let root = root.to_path_buf();
    let (path, guard, pool) = tokio::task::spawn_blocking(move || {
        let directory = state::state_directory(&root)?;
        let guard = Arc::new(crate::claim(&root)?);
        let shared = rift_index::WorkspaceContentCache::compact_repository(&root)?;
        let path = if shared {
            None
        } else {
            let path = rift_index::DatabaseName::Index.path(&directory);
            state::regular_file(&path)?.then_some(path)
        };
        if path.is_none() && !shared {
            return Err(unavailable(
                "compact index",
                "the workspace has no saved index",
            ));
        }
        Ok::<_, RiftError>((path, guard, crate::storage::configured_pool(&root)))
    })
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
    let compacted = database.compact_index().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let closed = database.shutdown(deadline).await;
    compacted.and(closed).map(|()| false)
}

pub(crate) fn accept_revisions(revisions: u64) -> Result<(), RiftError> {
    if !(1..=HISTORY_REVISIONS_MAX).contains(&revisions) {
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
