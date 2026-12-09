//! The indexes the checkouts of one repository share inside one serving process.
//!
//! A linked worktree holds almost every file its repository's other checkouts hold. The
//! first checkout a process serves derives its whole index. Each later one takes the
//! complete index of a checkout already served as its peer, and reads, parses, and analyzes
//! only the files that differ from it.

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
    /// The complete index another served checkout publishes, with that checkout's root.
    Peer(Arc<rift_index::WorkspaceIndex>, PathBuf),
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
            Some((peer, peer_root)) => PeerSeed::Peer(peer, peer_root),
            None => PeerSeed::Whole(whole),
        })
    }

    /// The complete index another served checkout publishes now, with that checkout's
    /// root. Waits for no preparation.
    pub(crate) async fn published_beside(
        &self,
        root: &Path,
    ) -> Option<(Arc<rift_index::WorkspaceIndex>, PathBuf)> {
        for (peer_root, state) in self.served_beside(root) {
            let current = Arc::clone(&state.read().await.current);
            if current.preparation.is_none() {
                return Some((current.reads.workspace_index_handle(), peer_root));
            }
        }
        None
    }

    /// The complete index the main worktree publishes now, as the base of the checkout at
    /// `root`. Waits for nothing.
    ///
    /// Answers nothing for the main worktree itself, while the main worktree is not
    /// served or still prepares, and while its publication is being replaced: the next
    /// complete capture of `root` asks again.
    pub(crate) fn base_for(&self, root: &Path) -> Option<Arc<rift_index::WorkspaceIndex>> {
        if self.is_base(root) {
            return None;
        }
        let state = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&*self.authority_root)?
            .upgrade()?;
        let current = Arc::clone(&state.try_read().ok()?.current);
        current
            .preparation
            .is_none()
            .then(|| current.reads.workspace_index_handle())
    }

    /// Whether `root` is the main worktree, whose publication the other checkouts are
    /// layered over.
    pub(crate) fn is_base(&self, root: &Path) -> bool {
        root == &*self.authority_root
    }

    /// Every served checkout but the one at `root`, the main worktree first.
    fn served_beside(&self, root: &Path) -> Vec<(PathBuf, Arc<RwLock<IndexState>>)> {
        let checkouts = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut served = checkouts
            .iter()
            .filter(|(peer_root, _)| peer_root.as_path() != root)
            .filter_map(|(peer_root, state)| Some((peer_root.clone(), state.upgrade()?)))
            .collect::<Vec<_>>();
        served.sort_by_key(|(peer_root, _)| peer_root.as_path() != &*self.authority_root);
        served
    }
}
