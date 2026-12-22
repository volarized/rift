//! The indexes the checkouts of one repository share inside one serving process.
//!
//! A linked worktree holds almost every file its repository's main checkout holds. The
//! main checkout derives its whole index. A linked worktree lays its index over the
//! complete index the main checkout publishes, its base, and reads, parses, and analyzes
//! only the files that differ from it. A linked worktree admitted before the main
//! checkout published derives its whole index, and no worktree is the base of another.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::{OwnedMutexGuard, RwLock};
use tokio_util::sync::CancellationToken;

use crate::validation::IndexState;

/// The served checkouts of one repository, each with the index state it publishes.
///
/// A checkout is held weakly: one that stopped serving leaves with its server.
#[derive(Clone, Debug)]
pub(crate) struct PeerIndexes {
    /// The checkout asked first, when it serves: the main worktree.
    authority_root: Arc<Path>,
    published: Arc<Mutex<BTreeMap<PathBuf, Weak<RwLock<IndexState>>>>>,
    /// Held by the one preparation that derives its whole index. A checkout admitted
    /// beside it waits here and then takes that index, instead of deriving a second one.
    whole: Arc<tokio::sync::Mutex<()>>,
}

/// What one checkout's initial preparation starts from.
pub(crate) enum PeerSeed {
    /// The complete index the main checkout publishes, with its root.
    Base(rift_index::WorkspaceBase, PathBuf),
    /// No served checkout publishes a complete index. The preparation derives its whole
    /// index and keeps the guard until it ends, so the checkouts admitted meanwhile wait.
    Whole(OwnedMutexGuard<()>),
}

impl PeerIndexes {
    /// The checkouts of the repository whose main worktree is `authority_root`.
    pub(crate) fn new(authority_root: &Path) -> Self {
        Self {
            authority_root: Arc::from(authority_root),
            published: Arc::default(),
            whole: Arc::default(),
        }
    }

    /// Records the index state the checkout at `root` publishes.
    pub(crate) fn serve(&self, root: &Path, published: &Arc<RwLock<IndexState>>) {
        let mut checkouts = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        checkouts.retain(|_, state| state.strong_count() > 0);
        checkouts.insert(root.to_path_buf(), Arc::downgrade(published));
    }

    /// Worktrees whose complete index this serving process holds now.
    pub(crate) async fn indexed_roots(&self) -> std::collections::BTreeSet<PathBuf> {
        let mut indexed = std::collections::BTreeSet::new();
        for (root, state) in self.served() {
            if state.read().await.current.preparation.is_none()
                && let Ok(root) = tokio::fs::canonicalize(root).await
            {
                indexed.insert(root);
            }
        }
        indexed
    }

    /// What the initial preparation of the checkout at `root` starts from, or nothing
    /// when `cancellation` fires first.
    ///
    /// Waits while another checkout derives its whole index.
    pub(crate) async fn seed_for(
        &self,
        root: &Path,
        cancellation: &CancellationToken,
    ) -> Option<PeerSeed> {
        let whole = tokio::select! {
            () = cancellation.cancelled() => return None,
            whole = Arc::clone(&self.whole).lock_owned() => whole,
        };
        Some(match self.published_beside(root).await {
            Some((base, base_root)) => PeerSeed::Base(base, base_root),
            None => PeerSeed::Whole(whole),
        })
    }

    /// The complete index the main checkout publishes now, with its root, as the base a
    /// linked worktree's index is laid over. Waits for no preparation.
    ///
    /// The main checkout has no base: it builds whole. A linked worktree is never a base,
    /// whatever it published.
    pub(crate) async fn published_beside(
        &self,
        root: &Path,
    ) -> Option<(rift_index::WorkspaceBase, PathBuf)> {
        if root == &*self.authority_root {
            return None;
        }
        let state = self.main_checkout()?;
        let current = Arc::clone(&state.read().await.current);
        if current.preparation.is_some() {
            return None;
        }
        let index = current.reads.workspace_index_handle();
        if index.base().is_some() {
            return None;
        }
        let generation = stored_generation(&index, &current).await;
        Some((
            rift_index::WorkspaceBase::new(generation, index),
            self.authority_root.to_path_buf(),
        ))
    }

    /// Every served checkout.
    fn served(&self) -> Vec<(PathBuf, Arc<RwLock<IndexState>>)> {
        let checkouts = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        checkouts
            .iter()
            .filter_map(|(root, state)| Some((root.clone(), state.upgrade()?)))
            .collect()
    }

    /// The index state the main checkout publishes, while it is served.
    fn main_checkout(&self) -> Option<Arc<RwLock<IndexState>>> {
        let checkouts = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        checkouts.get(&*self.authority_root)?.upgrade()
    }
}

/// The repository generation the main checkout committed for `index`, the publication its
/// workspace holds, when its lexical write has committed it.
///
/// The generation is the one whose revision is the one `index` holds, so it stores the
/// tree the base answers for. A write still pending, a store that keeps no repository
/// generations, and a read that fails each leave the base without a generation: the stored
/// publication of the worktree then names its parent when it publishes, from the base's
/// own checkout, which reads the generation again.
async fn stored_generation(
    index: &Arc<rift_index::WorkspaceIndex>,
    published: &crate::validation::PublishedWorkspace,
) -> Option<i64> {
    let policy = crate::validation::derivation_revision(
        &rift_analysis::analyzer_revision().0,
        &published.configuration,
    );
    let handle = Arc::clone(index);
    let stored = tokio::task::spawn_blocking(move || {
        handle
            .repository_generation(&policy)
            .map(|read| read.map(|read| read.generation()))
    })
    .await;
    match stored {
        Ok(Ok(generation)) => generation,
        Ok(Err(error)) => {
            rift_tracing::warn!(
                component = "index",
                operation = "index.build",
                revision = %index.tree_revision(),
                error = %error,
                "the generation stored for the base index could not be read"
            );
            None
        }
        Err(error) => {
            rift_tracing::warn!(
                component = "index",
                operation = "index.build",
                revision = %index.tree_revision(),
                error = %error,
                "reading the generation stored for the base index did not finish"
            );
            None
        }
    }
}
