//! The indexes the checkouts of one repository share inside one serving process.
//!
//! A linked worktree holds almost every file its repository's main checkout holds. The
//! main checkout derives its whole index. A linked worktree lays its index over the
//! complete index the main checkout publishes, its base, and reads, parses, and analyzes
//! only the files that differ from it. A linked worktree admitted before the main
//! checkout published derives its whole index, and no worktree is the base of another.
//!
//! A linked worktree holds its base as the publication of one moment. When the main
//! checkout publishes every file of the commit its `HEAD` moved to, each linked worktree is
//! compared with that publication, and one that shares half of its tree with it rebases onto
//! it, in memory, and drops the old base once its own index replaced it. A worktree whose
//! index was derived under other inputs, such as another language selection in its own
//! `rift.toml`, keeps the base it holds, and so does one whose branch is far from the new
//! commit. The main checkout's uncommitted edits publish its own index and rebase no
//! worktree.
//!
//! An edit of the main checkout publishes an overlay of the last index it built whole, so
//! that index stays the base the worktrees share. A commit folds the main checkout's
//! publication into a new whole index in the background.
//!
//! Each edit resolves again every file whose rows the checkout's base does not hold as the
//! checkout has them. Once these are more than [`RESOLVED_FILES_MAX`] in the main checkout,
//! its uncommitted edits are folded into a new whole index, in the background. Its next
//! publication is that index, or is laid over it, without a read of the unchanged files, and
//! the count starts again.
//!
//! A linked worktree holds its difference to the main checkout, however many files a branch
//! changes, and a whole index of its own only once more than half of its files are resolved
//! again. Before one is folded, in the background as well, the worktree is compared with the
//! main checkout's present base, and lies over that one when half of its files or less are
//! left to resolve, as after a merge or a switch back. A worktree that holds a whole index
//! of its own is compared when the main checkout commits, and when its own `HEAD` moves, as
//! after a switch to a branch nearer to the main checkout. It goes back to an overlay once
//! three eighths of its files or less are left to resolve, so one that stays near a half
//! keeps the index it has.
//!
//! A fold holds no turn of the collection gate, so no edit waits for it. It starts, and
//! goes from one of its phases to the next, while no build and no read waits, and it runs
//! on one thread. It ends early when the publication took another base meanwhile. One fold
//! or comparison runs at a time, so they hold one whole index at most beside those the
//! checkouts publish; the files themselves are shared. How many checkouts are served, and
//! how long an idle one is, bounds the indexes they hold.
//!
//! A worktree prepared before the main checkout holds every file. Once the main checkout is
//! ready each of them is compared with its index in the background, one after the other, and
//! lets go of its own when it lies near.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use futures_util::future::BoxFuture;
use rift_error::RiftError;
use tokio::sync::{OwnedMutexGuard, RwLock};
use tokio_util::sync::CancellationToken;

use crate::RiftMcp;
use crate::collection_gate::{CollectionGate, READS_WAIT_MAX, ReadsWait};
use crate::repository_http::{RepositoryRequestActivity, RepositoryWorkspaceRegistry};
use crate::validation::{
    IndexState, IndexValidation, takes_files_of_another_checkout, whole_index_beneath,
};

/// The files each edit of the main checkout may resolve again before its uncommitted edits
/// are folded. They are folded for one index, the one its next edits and the worktrees share.
///
/// Resolving the 1,140 recorded files of a Python project of 3,138 files took 0.75 s, so
/// 256 files take about 170 ms of the second an edit has.
const RESOLVED_FILES_MAX: usize = 256;

/// The files each edit of a checkout of `file_count` files may resolve again before the
/// checkout gets another whole index. A linked worktree has none of its own while its base
/// answers for half of its files: every whole index costs as much as the main checkout's.
const fn resolved_files_max(is_main: bool, file_count: usize) -> usize {
    if is_main {
        RESOLVED_FILES_MAX
    } else {
        file_count / 2
    }
}

/// The files a linked worktree of `file_count` files that has a whole index of its own may
/// resolve over the main checkout's base to give that index up. They are fewer than the ones
/// that made it whole, so the edits around one limit do not build it again and again.
pub(crate) const fn returning_files_max(file_count: usize) -> usize {
    file_count.saturating_mul(3) / 8
}

/// The served checkouts of one repository, each with the index state it publishes.
///
/// A checkout is held weakly: one that stopped serving leaves with its server.
#[derive(Clone, Debug)]
pub(crate) struct PeerIndexes {
    /// The checkout asked first, when it serves: the main worktree.
    authority_root: Arc<Path>,
    published: Arc<Mutex<BTreeMap<PathBuf, ServedCheckout>>>,
    heads: Arc<Mutex<MainHeads>>,
    /// Held by the one preparation that derives its whole index. A checkout admitted
    /// beside it waits here and then takes that index, instead of deriving a second one.
    whole: Arc<tokio::sync::Mutex<()>>,
    /// Held while a checkout's difference is folded into a whole index, or compared with
    /// the main checkout's.
    folding: Arc<tokio::sync::Mutex<()>>,
    /// The checkouts whose fold waits for that turn, each with one task.
    awaiting_fold: Arc<Mutex<BTreeSet<PathBuf>>>,
    /// The registry that opens a checkout nobody asked about yet.
    registry: Arc<OnceLock<Weak<RepositoryWorkspaceRegistry>>>,
}

/// The commits the main checkout's `HEAD` named as two of its captures started.
///
/// Git moves `HEAD` once it wrote the files, so a whole capture that started at a commit
/// holds all of its files. One that started before the move can hold a part of them,
/// whatever `HEAD` names by the time it publishes.
#[derive(Debug, Default)]
struct MainHeads {
    /// The last capture of every file of a commit the main checkout published.
    published: Option<String>,
    /// The capture behind the publication the worktrees last took as their base.
    based: Option<String>,
}

/// One served checkout: the state it publishes and the validation that observes its tree.
#[derive(Clone, Debug)]
struct ServedCheckout {
    state: Weak<RwLock<IndexState>>,
    validation: Weak<IndexValidation>,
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
            heads: Arc::default(),
            whole: Arc::default(),
            folding: Arc::default(),
            awaiting_fold: Arc::default(),
            registry: Arc::default(),
        }
    }

    /// Opens the checkouts of the repository through `registry` from now on.
    pub(crate) fn open_through(&self, registry: &Arc<RepositoryWorkspaceRegistry>) {
        // One registry owns these checkouts, and it calls this once.
        let _ = self.registry.set(Arc::downgrade(registry));
    }

    /// The server of the checkout at `root`, opened on its first request, with the activity
    /// that keeps it from idle release. None when no registry serves the repository, or it has
    /// no place for that checkout.
    ///
    /// The future is boxed: a server is opened by code that builds servers.
    pub(crate) fn opened(
        &self,
        root: PathBuf,
    ) -> BoxFuture<'static, Result<Option<(RiftMcp, RepositoryRequestActivity)>, RiftError>> {
        let registry = self.registry.get().and_then(Weak::upgrade);
        Box::pin(async move {
            match registry {
                Some(registry) => registry.server_for(&root).await,
                None => Ok(None),
            }
        })
    }

    /// Whether the checkout at `root` is the main one.
    pub(crate) fn is_main(&self, root: &Path) -> bool {
        root == &*self.authority_root
    }

    /// Records the index state the checkout at `root` publishes.
    pub(crate) fn serve(
        &self,
        root: &Path,
        published: &Arc<RwLock<IndexState>>,
        validation: &Arc<IndexValidation>,
    ) {
        let mut checkouts = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        checkouts.retain(|_, served| served.state.strong_count() > 0);
        checkouts.insert(
            root.to_path_buf(),
            ServedCheckout {
                state: Arc::downgrade(published),
                validation: Arc::downgrade(validation),
            },
        );
    }

    /// Indexed places in the repository, including those whose workspace is closed.
    pub(crate) async fn indexed_places(&self) -> Option<BTreeSet<PathBuf>> {
        let registry = self.registry.get()?.upgrade()?;
        Some(registry.indexed_places().await)
    }

    /// Worktrees whose complete index this serving process holds now, as served.
    /// The map resolves these paths on the same worker that lists worktrees.
    pub(crate) async fn indexed_roots(&self) -> std::collections::BTreeSet<PathBuf> {
        let mut indexed = std::collections::BTreeSet::new();
        for (root, served) in self.served() {
            let Some(state) = served.state.upgrade() else {
                continue;
            };
            if state.read().await.current.preparation.is_none() {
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
        // Before the base is read: a publication that lands in between then finds another
        // commit recorded, and is offered to this worktree too.
        self.record_base_taken();
        let base = self.main_base().await?;
        Some((base, self.authority_root.to_path_buf()))
    }

    /// The publication of the main checkout, once it answers for every file.
    async fn main_publication(&self) -> Option<Arc<crate::validation::PublishedWorkspace>> {
        self.publication(&self.authority_root).await
    }

    /// The publication of the checkout at `root`, once it answers for every file.
    async fn publication(&self, root: &Path) -> Option<Arc<crate::validation::PublishedWorkspace>> {
        let state = self.checkout(root)?.state.upgrade()?;
        let current = Arc::clone(&state.read().await.current);
        current.preparation.is_none().then_some(current)
    }

    /// The complete index of the main checkout that holds every file, pinned at its stored
    /// generation: the fold it was asked to take and did not publish yet, the one it
    /// publishes now, or the base its edits lie over.
    async fn main_base(&self) -> Option<rift_index::WorkspaceBase> {
        let current = self.main_publication().await?;
        let index = self
            .checkout(&self.authority_root)
            .and_then(|served| served.validation.upgrade())
            .and_then(|validation| validation.next_base(&current))
            .unwrap_or_else(|| whole_index_beneath(&current));
        prepare_pinned_reads(&index).await;
        let generation = stored_generation(&index, &current).await;
        Some(rift_index::WorkspaceBase::new(generation, index))
    }

    fn locked_heads(&self) -> std::sync::MutexGuard<'_, MainHeads> {
        self.heads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records that a worktree takes the main checkout's publication as its base, unless
    /// the worktrees already hold one: the next one offered to them then replaces both.
    fn record_base_taken(&self) {
        let mut held = self.locked_heads();
        let heads = &mut *held;
        if heads.based.is_none() {
            heads.based.clone_from(&heads.published);
        }
    }

    /// Called as the initial preparation of the checkout at `root` starts, before it reads
    /// a file. The index the main checkout then publishes is the first one a worktree can
    /// take as its base.
    pub(crate) async fn preparation_started(&self, root: &Path) {
        if !self.is_main(root) {
            return;
        }
        let root = root.to_path_buf();
        if let Ok(Some(head)) = tokio::task::spawn_blocking(move || main_head(&root)).await {
            self.locked_heads().published = Some(head);
        }
    }

    /// Whether the worktrees hold a base captured at another commit than `head`.
    pub(crate) fn bases_differ_from(&self, head: &str) -> bool {
        self.locked_heads()
            .based
            .as_deref()
            .is_some_and(|based| based != head)
    }

    /// Called after the checkout at `root` published every file of the commit `head`: by a
    /// whole capture that started there, by a capture of the files the commit moved, or
    /// before the commit, which then moved none. When it is the main checkout and the
    /// worktrees hold a base captured at another commit, every linked worktree that lies
    /// over a base takes this publication as its base, folded when it is an overlay: it
    /// rebases when its supervisor runs, and lets go of the base it held.
    ///
    /// A publication captured at the same commit, such as one that holds the main
    /// checkout's uncommitted edits, rebases no worktree.
    pub(crate) async fn main_published(&self, root: &Path, head: String, gate: &CollectionGate) {
        if root != &*self.authority_root {
            return;
        }
        let Some(current) = self.main_publication().await else {
            return;
        };
        let whole = current.reads.workspace_index().base().is_none();
        if whole {
            // An overlay gives a worktree the base it lies over, which is of an earlier
            // commit: a worktree that takes it is then offered the fold of this one.
            self.locked_heads().published = Some(head.clone());
        }
        if !self.bases_differ_from(&head) {
            self.fold_outgrown(root, gate).await;
            return;
        }
        self.locked_heads().based = Some(head.clone());
        if !whole {
            let fold = self
                .clone()
                .fold(root.to_path_buf(), Some(head), gate.clone(), None);
            drop(tokio::spawn(fold));
        } else if let Some(base) = self.main_base().await {
            self.offer(&base, gate);
        }
    }

    /// Folds the difference of the checkout at `root` in the background once each edit
    /// resolves more files for it than [`resolved_files_max`]. While another fold or a
    /// comparison runs, one task for each checkout waits for its turn and then goes by what
    /// the checkout publishes by that time, so no later publication has to ask again.
    pub(crate) async fn fold_outgrown(&self, root: &Path, gate: &CollectionGate) {
        if !self.outgrew_base(root).await {
            return;
        }
        if let Ok(folding) = Arc::clone(&self.folding).try_lock_owned() {
            let fold = self
                .clone()
                .fold(root.to_path_buf(), None, gate.clone(), Some(folding));
            drop(tokio::spawn(fold));
            return;
        }
        if !self.locked_awaiting_fold().insert(root.to_path_buf()) {
            return;
        }
        let (peers, root, gate) = (self.clone(), root.to_path_buf(), gate.clone());
        drop(tokio::spawn(async move {
            let folding = peers.folding_turn(&root).await;
            // Before the publication is read: one that lands after it asks for a turn of its
            // own.
            peers.locked_awaiting_fold().remove(&root);
            if folding.is_some() && peers.outgrew_base(&root).await {
                peers.fold(root, None, gate, folding).await;
            }
        }));
    }

    /// Whether each edit of the checkout at `root` resolves more files than
    /// [`resolved_files_max`], and the checkout has no base yet to take that ends this.
    async fn outgrew_base(&self, root: &Path) -> bool {
        let Some(current) = self.publication(root).await else {
            return false;
        };
        let index = current.reads.workspace_index();
        let is_main = root == &*self.authority_root;
        index.resolved_file_count() > resolved_files_max(is_main, index.file_count())
            && !self
                .serving(root)
                .and_then(|(validation, _)| validation.upgrade())
                .is_some_and(|validation| validation.owes_base(&current))
    }

    fn locked_awaiting_fold(&self) -> std::sync::MutexGuard<'_, BTreeSet<PathBuf>> {
        self.awaiting_fold
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Builds the publication of the checkout at `root` as an index that holds every file,
    /// and hands it to that checkout. An edit published meanwhile stays: it is laid over the
    /// fold. A linked worktree near the main checkout's base takes that one instead, and
    /// nothing is folded.
    ///
    /// `head` is the commit the publication holds, when the fold follows a commit of the
    /// main checkout: the fold is then offered to each linked worktree. The fold of a commit
    /// that another one followed while it waited builds nothing, because the fold of the
    /// later commit waits behind it. A stopped checkout ends its fold at the next phase, and
    /// so does a publication over another base; the fold of a commit then starts again.
    async fn fold(
        self,
        root: PathBuf,
        head: Option<String>,
        gate: CollectionGate,
        folding: Option<OwnedMutexGuard<()>>,
    ) {
        let folding = match folding {
            Some(folding) => Some(folding),
            None => self.folding_turn(&root).await,
        };
        let Some(_folding) = folding else {
            return;
        };
        let reads = ReadsWait::new(READS_WAIT_MAX);
        while let Some((validation, cancellation)) = self.serving(&root) {
            if !gate.give_way(&reads, &cancellation).await
                || head
                    .as_deref()
                    .is_some_and(|head| self.bases_differ_from(head))
            {
                return;
            }
            let Some(current) = self.publication(&root).await else {
                return;
            };
            let found = whole_index_beneath(&current);
            let index = current.reads.workspace_index_handle();
            drop(current);
            if Arc::ptr_eq(&found, &index) {
                // A whole capture replaced the edits while an earlier fold ran.
                if head.is_some() {
                    self.offer(&rift_index::WorkspaceBase::new(None, index), &gate);
                }
                return;
            }
            let main = self.main_base_beside(&root, &found).await;
            let turn = Yielding {
                gate: gate.clone(),
                reads: reads.clone(),
                cancellation: cancellation.clone(),
                validation: std::sync::Weak::clone(&validation),
                found: Arc::clone(&found),
            };
            let folded = turn.run(move |gives_way| {
                if let Some(main) = main
                    && let Some(laid) = laid_near(&index, &main, gives_way)?
                {
                    return Ok(laid);
                }
                rift_tracing::traced!(component = "index", operation = "index.fold", {
                    index.folded(gives_way).map(|folded| {
                        if !gives_way() {
                            folded.prepare_reads();
                        }
                        // The checkout's next edit lies over the fold, and so do the reads
                        // after it.
                        if !gives_way() {
                            folded.prepare_edits();
                        }
                        if !gives_way() {
                            folded.prepare_uses();
                        }
                        if !gives_way() {
                            let _ = folded.static_use_count();
                        }
                        Arc::new(folded)
                    })
                })
            });
            let folded = match folded.await {
                Ok(folded) => folded,
                Err(_) if cancellation.is_cancelled() => return,
                Err(_) if !lies_over(&validation, &found) => {
                    if head.is_some() {
                        continue;
                    }
                    return;
                }
                Err(error) => {
                    rift_tracing::warn!(
                        component = "index",
                        operation = "index.fold",
                        root = %root.display(),
                        error = %error,
                        "a checkout's edits could not be folded into a new base"
                    );
                    return;
                }
            };
            ask_to_take(&root, &validation, found, Arc::clone(&folded));
            if head.is_some() {
                self.offer(&rift_index::WorkspaceBase::new(None, folded), &gate);
            }
            return;
        }
    }

    /// The turn of the checkout at `root` among the folds and comparisons, which run one at a
    /// time; none once that checkout stops. The one before it can wait for as long as another
    /// checkout is busy.
    async fn folding_turn(&self, root: &Path) -> Option<OwnedMutexGuard<()>> {
        let (_, cancellation) = self.serving(root)?;
        tokio::select! {
            biased;
            () = cancellation.cancelled() => None,
            folding = Arc::clone(&self.folding).lock_owned() => Some(folding),
        }
    }

    /// The main checkout's base, when the linked worktree at `root` lies over another whole
    /// index, `found`. The main checkout has none beside its own.
    async fn main_base_beside(
        &self,
        root: &Path,
        found: &Arc<rift_index::WorkspaceIndex>,
    ) -> Option<rift_index::WorkspaceBase> {
        if root == &*self.authority_root {
            return None;
        }
        self.main_base()
            .await
            .filter(|base| !Arc::ptr_eq(base.index(), found))
    }

    /// Offers `base` to each linked worktree: one that is near it rebases onto it.
    fn offer(&self, base: &rift_index::WorkspaceBase, gate: &CollectionGate) {
        for (root, served) in self.served() {
            if root == *self.authority_root {
                continue;
            }
            if let Some(validation) = served.validation.upgrade() {
                validation.set_rebase_target(base.clone());
                self.compare_with_offered(&root, gate);
            }
        }
    }

    /// Compares the linked worktree at `root` with the base last offered to it, in the
    /// background. A worktree still in preparation is compared once it is prepared.
    pub(crate) fn compare_with_offered(&self, root: &Path, gate: &CollectionGate) {
        let compared = self.clone().compared(root.to_path_buf(), gate.clone());
        drop(tokio::spawn(compared));
    }

    /// Asks the worktree at `root` to lie over the base last offered to it when it is near
    /// that base, and drops the offer otherwise.
    async fn compared(self, root: PathBuf, gate: CollectionGate) {
        let Some(_folding) = self.folding_turn(&root).await else {
            return;
        };
        let reads = ReadsWait::new(READS_WAIT_MAX);
        while let Some((validation, cancellation)) = self.serving(&root) {
            if !gate.give_way(&reads, &cancellation).await {
                return;
            }
            let offered = validation
                .upgrade()
                .and_then(|validation| validation.rebase_target());
            let (Some(base), Some(current)) = (offered, self.publication(&root).await) else {
                return;
            };
            let found = whole_index_beneath(&current);
            if Arc::ptr_eq(&found, base.index()) {
                if let Some(validation) = validation.upgrade() {
                    validation.drop_target(base.index());
                }
                return;
            }
            let index = current.reads.workspace_index_handle();
            drop(current);
            let turn = Yielding {
                gate: gate.clone(),
                reads: reads.clone(),
                cancellation: cancellation.clone(),
                validation: std::sync::Weak::clone(&validation),
                found: Arc::clone(&found),
            };
            let target = base.clone();
            let near = turn
                .run(move |gives_way| laid_near(&index, &target, gives_way))
                .await;
            match near {
                Ok(Some(laid)) => ask_to_take(&root, &validation, found, laid),
                Ok(None) => {
                    if let Some(validation) = validation.upgrade() {
                        validation.drop_target(base.index());
                    }
                }
                Err(_) if cancellation.is_cancelled() => {}
                Err(_) if !lies_over(&validation, &found) => continue,
                Err(error) => rift_tracing::warn!(
                    component = "index",
                    operation = "index.build",
                    root = %root.display(),
                    error = %error,
                    "a worktree could not be compared with the main checkout's new base"
                ),
            }
            return;
        }
    }

    /// The validation of the checkout at `root` and the token that stops it, while it is
    /// served.
    fn serving(&self, root: &Path) -> Option<(Weak<IndexValidation>, CancellationToken)> {
        let validation = self.checkout(root)?.validation;
        let cancellation = validation.upgrade()?.cancellation.clone();
        Some((validation, cancellation))
    }

    /// Called after the initial preparation of the checkout at `root` published its complete
    /// index. When it is the main checkout, each linked worktree prepared before it holds
    /// every file itself: this index is offered to it as its base.
    pub(crate) async fn main_prepared(&self, root: &Path, gate: &CollectionGate) {
        if root != &*self.authority_root {
            return;
        }
        // The first edit lies over this index: what its reads build lazily is built before.
        if let Some(current) = self.main_publication().await {
            let index = current.reads.workspace_index_handle();
            drop(tokio::spawn(async move {
                prepare_pinned_reads(&index).await;
            }));
        }
        if self
            .served()
            .iter()
            .all(|(root, _)| *root == *self.authority_root)
        {
            return;
        }
        self.record_base_taken();
        if let Some(base) = self.main_base().await {
            self.offer(&base, gate);
        }
    }

    /// Called after the checkout at `root` published the files of the commit its own `HEAD`
    /// moved to. A linked worktree that lies over another whole index than the main
    /// checkout's, its own or a former base, is compared with that one in the background: a
    /// switch or a merge may have brought it near.
    pub(crate) fn head_moved(&self, root: &Path, gate: &CollectionGate) {
        if root == &*self.authority_root {
            return;
        }
        let (peers, root, gate) = (self.clone(), root.to_path_buf(), gate.clone());
        drop(tokio::spawn(async move {
            {
                // A fold of the main checkout under way offers a newer base first.
                let Some(_folding) = peers.folding_turn(&root).await else {
                    return;
                };
                peers.record_base_taken();
                let Some(base) = peers.main_base().await else {
                    return;
                };
                let Some((validation, _)) = peers.serving(&root) else {
                    return;
                };
                if let Some(validation) = validation.upgrade() {
                    validation.set_rebase_target_if_none(base);
                }
            }
            peers.compared(root, gate).await;
        }));
    }

    /// Every served checkout.
    fn served(&self) -> Vec<(PathBuf, ServedCheckout)> {
        let checkouts = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        checkouts
            .iter()
            .filter(|(_, served)| served.state.strong_count() > 0)
            .map(|(root, served)| (root.clone(), served.clone()))
            .collect()
    }

    /// The checkout at `root`, when it was served.
    fn checkout(&self, root: &Path) -> Option<ServedCheckout> {
        let checkouts = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        checkouts.get(root).cloned()
    }
}

/// Whether the publication of `validation` still lies over the whole index `found`.
pub(crate) fn lies_over(
    validation: &Weak<IndexValidation>,
    found: &Arc<rift_index::WorkspaceIndex>,
) -> bool {
    validation
        .upgrade()
        .is_some_and(|validation| validation.lies_over(found))
}

/// Asks the checkout at `root` to lie over the base of `laid` in place of `found`.
fn ask_to_take(
    root: &Path,
    validation: &Weak<IndexValidation>,
    found: Arc<rift_index::WorkspaceIndex>,
    laid: Arc<rift_index::WorkspaceIndex>,
) {
    let Some(validation) = validation.upgrade() else {
        return;
    };
    // A checkout that built over another index meanwhile holds a newer one.
    if validation.lies_over(&found)
        && let Err(error) = validation.take_base(found, laid)
    {
        rift_tracing::warn!(
            component = "index",
            operation = "index.fold",
            root = %root.display(),
            error = %error,
            "a checkout could not be asked to take a new base"
        );
    }
}

/// The tree of `index`, a linked worktree's, laid over `base`, or `None` when it needs a
/// whole index of its own beside that base, or is not near enough to give up the one it has.
/// The files that differ are counted first, so a tree far from `base` is not resolved over
/// it.
fn laid_near(
    index: &rift_index::WorkspaceIndex,
    base: &rift_index::WorkspaceBase,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Arc<rift_index::WorkspaceIndex>>, rift_error::RiftError> {
    let files_max = if takes_files_of_another_checkout(index) {
        resolved_files_max(false, index.file_count())
    } else {
        returning_files_max(index.file_count())
    };
    if index
        .files_beside(base.index())
        .is_none_or(|files| files > files_max)
    {
        return Ok(None);
    }
    let laid = index.relaid_over(base, cancelled)?;
    Ok(laid
        .filter(|laid| laid.resolved_file_count() <= files_max)
        .map(Arc::new))
}

/// Work on the index of one checkout that gives way to its builds and reads.
#[derive(Clone)]
pub(crate) struct Yielding {
    pub(crate) gate: CollectionGate,
    /// How long the work still waits for reads.
    pub(crate) reads: ReadsWait,
    pub(crate) cancellation: CancellationToken,
    pub(crate) validation: Weak<IndexValidation>,
    /// The whole index the publication lies over: the work is of no use once it left it.
    pub(crate) found: Arc<rift_index::WorkspaceIndex>,
}

impl Yielding {
    /// Wait for builds and reads before starting work on the shared pool.
    /// Between phases, help with queued jobs until the checkout stops or its
    /// publication lies over another index.
    async fn run<Answer: Send + 'static>(
        self,
        work: impl FnOnce(&(dyn Fn() -> bool + Sync)) -> Result<Answer, rift_error::RiftError>
        + Send
        + 'static,
    ) -> Result<Answer, rift_error::RiftError> {
        self.run_awaited(|| false, work).await
    }

    /// As [`Self::run`] on the server pool, and gives way no longer while
    /// `is_awaited` answers that a request waits for the work itself.
    pub(crate) async fn run_awaited<Answer: Send + 'static>(
        self,
        is_awaited: impl Fn() -> bool + Send + Sync + 'static,
        work: impl FnOnce(&(dyn Fn() -> bool + Sync)) -> Result<Answer, rift_error::RiftError>
        + Send
        + 'static,
    ) -> Result<Answer, rift_error::RiftError> {
        let failed = |detail: String| {
            rift_error::errors::server::read_task()
                .operation("index fold")
                .detail(detail)
                .error()
        };
        let pool = self
            .gate
            .pool()
            .ok_or_else(|| failed("no worker pool".to_owned()))?;
        // A worker waiting for the parallel part of a read can take this job
        // itself. Waiting for that read inside the pool then waits for the
        // worker's own return. Give way before submitting the job, until a
        // comparison asks for this very commit.
        {
            let free = self.gate.give_way(&self.reads, &self.cancellation);
            tokio::pin!(free);
            while !is_awaited() {
                tokio::select! {
                    _ = &mut free => break,
                    () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                }
            }
        }
        crate::blocking::on_pool(&pool, move || {
            let gives_way = || {
                let ends = || self.cancellation.is_cancelled() || is_awaited();
                self.gate.help_while_busy(&self.reads, &ends);
                self.cancellation.is_cancelled() || !lies_over(&self.validation, &self.found)
            };
            work(&gives_way)
        })
        .await
        .map_err(|_| failed("the fold ended without an answer".to_owned()))?
    }
}

/// Builds the reads a base keeps lazily, its declaration inventory, symbol view and
/// documentation layer, when it is pinned: every worktree laid over it and the main
/// checkout's own reads share them, so the first worktree no more pays for them than the
/// fifth does. A publication whose reads are prepared builds nothing.
async fn prepare_pinned_reads(index: &Arc<rift_index::WorkspaceIndex>) {
    if index.reads_prepared() {
        return;
    }
    let held = Arc::clone(index);
    let _ = tokio::task::spawn_blocking(move || {
        rift_tracing::traced!(
            component = "index",
            operation = "index.prepare_pinned_reads",
            {
                held.prepare_reads();
            }
        );
    })
    .await;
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

/// The commit the `HEAD` of the checkout at `root` names, when it names one.
pub(crate) fn main_head(root: &Path) -> Option<String> {
    rift_history::Repository::open(root)
        .ok()?
        .resolve("HEAD")
        .ok()
        .map(|head| head.commit_id())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use rift_core::ProjectPath;
    use rift_history::fixture::{commit_all, commit_settled, git, init};
    use rift_index::repository_generation::RepositoryLexicalBounds;
    use rift_index::{ChangeSet, LexicalIndexLimits, WorkspaceIndex};
    use rift_ranking::{BodyTerms, ParsedQuery, QueryPhase};
    use rift_search::SearchIndex;
    use tokio::sync::mpsc;

    use super::*;
    use crate::blocking::{CollectionLane, WorkerLanes};
    use crate::validation::tests::{
        commit_state_within_bound, compare_with_head, held_capture, initial_preparation_context,
        owed_within_bound, published_facts, running_within_bound, stable_candidate,
        with_read_context,
    };
    use crate::validation::{
        CaptureWorkspace, IndexSupervisorContext, LexicalCommitState, LexicalLane,
        PublishedWorkspace, RebuildOutcome, RebuildRequest, WorkspaceCandidate,
        build_workspace_candidate, compare_commits, configuration_file_state, derivation_revision,
        discover_initial_workspace, prepare_commit_behind, prepare_discovered_workspace,
        prepare_initial_workspace, rebuild_workspace, run_index_supervisor_with, unwatched,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// How long work under test sleeps between two looks.
    const FOLD_PAUSE: std::time::Duration = std::time::Duration::from_millis(5);

    /// A main checkout and a linked worktree that changed `lib.rs`, served beside each other
    /// with no supervisor and no watcher: a case runs each preparation and rebuild itself.
    struct Checkouts {
        _folders: [tempfile::TempDir; 2],
        _invalidations: [mpsc::Receiver<()>; 2],
        main: IndexSupervisorContext,
        linked: IndexSupervisorContext,
    }

    impl Checkouts {
        fn served() -> TestResult<Self> {
            let folder = tempfile::tempdir()?;
            let main = std::fs::canonicalize(folder.path())?;
            crate::server::hermetic_workspace(&main, "")?;
            let mut files = vec!["rift.toml".to_owned()];
            for name in ["lib", "wide"]
                .map(str::to_owned)
                .into_iter()
                .chain((0..24).map(|number| format!("extra{number}")))
            {
                let file = format!("{name}.rs");
                std::fs::write(main.join(&file), format!("pub fn {name}() {{}}\n"))?;
                files.push(file);
            }
            init(&main);
            commit_settled(&main, "add the shared files", &files);

            let parent = tempfile::tempdir()?;
            let linked = parent.path().join("agent-a");
            let linked_path = linked.to_str().ok_or("temporary path is UTF-8")?;
            git(
                &main,
                &["worktree", "add", "-q", "--detach", linked_path, "HEAD"],
            );
            let linked = std::fs::canonicalize(linked)?;
            // Settled as in the main checkout, so each clean file names its blob.
            let settled = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
            for file in &files {
                std::fs::File::options()
                    .write(true)
                    .open(linked.join(file))?
                    .set_modified(settled)?;
            }
            git(&linked, &["update-index", "--refresh"]);
            std::fs::write(linked.join("lib.rs"), "pub fn cedar() {}\n")?;

            let peers = PeerIndexes::new(&main);
            let (main, main_invalidations) = served_context(&peers, &main)?;
            let (linked, linked_invalidations) = served_context(&peers, &linked)?;
            Ok(Self {
                _folders: [folder, parent],
                _invalidations: [main_invalidations, linked_invalidations],
                main,
                linked,
            })
        }
    }

    fn served_context(
        peers: &PeerIndexes,
        root: &Path,
    ) -> TestResult<(IndexSupervisorContext, mpsc::Receiver<()>)> {
        let (mut context, invalidations) = initial_preparation_context(root)?;
        peers.serve(root, &context.published, &context.validation);
        context.peers = Some(peers.clone());
        Ok((context, invalidations))
    }

    /// Runs the rebuild `context` owes for what was observed so far.
    async fn rebuilt(
        context: &IndexSupervisorContext,
        capture: impl CaptureWorkspace + Send + 'static,
    ) -> Result<RebuildOutcome, rift_error::RiftError> {
        let request = context.validation.take_pending();
        rebuild_workspace(context, request, capture).await
    }

    /// Publishes the rebuild `context` owes for what was observed so far, and answers what it
    /// covered.
    async fn published_change_set(context: &IndexSupervisorContext) -> TestResult<ChangeSet> {
        let covered = Arc::new(Mutex::new(None));
        let recorded = Arc::clone(&covered);
        let capture = move |root: &Path, limits, request: &RebuildRequest| {
            let candidate = build_workspace_candidate(root, limits, request)?;
            if let WorkspaceCandidate::Stable { change_set, .. } = &candidate {
                *recorded.lock().unwrap_or_else(PoisonError::into_inner) = Some(change_set.clone());
            }
            Ok(candidate)
        };
        assert_eq!(rebuilt(context, capture).await?, RebuildOutcome::Published);
        let covered = covered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        Ok(covered.ok_or("a published rebuild has a change set")?)
    }

    /// The index the checkout publishes now.
    async fn held(context: &IndexSupervisorContext) -> Arc<WorkspaceIndex> {
        let current = Arc::clone(&context.published.read().await.current);
        current.reads.workspace_index_handle()
    }

    fn lies_over(index: &WorkspaceIndex, base: &Arc<WorkspaceIndex>) -> bool {
        index
            .base()
            .is_some_and(|held| Arc::ptr_eq(held.index(), base))
    }

    /// `git worktree add` writes `rift.toml` after the server opened the worktree. The first
    /// build reads the file and lies over the main checkout's index.
    #[tokio::test]
    async fn a_worktree_opened_before_its_configuration_was_written_lies_over_main() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        let file = linked.root.join("rift.toml");
        let configuration = std::fs::read(&file)?;
        std::fs::remove_file(&file)?;
        let peers = linked.peers.clone().ok_or("the worktree is served")?;
        let (linked, _linked_invalidations) = served_context(&peers, &linked.root)?;
        std::fs::write(&file, configuration)?;
        prepare_initial_workspace(&main).await?;
        let owed = linked.validation.observed_epoch();

        prepare_initial_workspace(&linked).await?;

        let published = Arc::clone(&linked.published.read().await.current);
        assert!(
            published.preparation.is_none(),
            "the first build is published"
        );
        assert_eq!(
            published.configuration.file_state,
            configuration_file_state(&linked.root)
        );
        let index = held(&linked).await;
        assert!(lies_over(&index, &held(&main).await));
        assert!(!index.symbols("cedar")?.is_empty());
        assert_eq!(
            linked.validation.observed_epoch(),
            owed,
            "no whole capture is owed"
        );
        Ok(())
    }

    /// A first build whose inclusion rules or `rift.toml` moved under it is not published. The
    /// one that follows answers under the rules in force and lies over the main checkout's
    /// index again.
    #[tokio::test]
    async fn a_worktree_whose_rules_moved_under_its_first_build_lies_over_main() -> TestResult {
        for moved in [".gitignore", "rift.toml"] {
            let Checkouts {
                _folders,
                _invalidations,
                main,
                linked,
            } = Checkouts::served()?;
            std::fs::write(linked.root.join("notes.rs"), "pub fn notes() {}\n")?;
            prepare_initial_workspace(&main).await?;
            let initial = discover_initial_workspace(&linked)
                .await?
                .ok_or("the discovery was cancelled")?;
            if moved == ".gitignore" {
                std::fs::write(linked.root.join(moved), "notes.rs\n")?;
            } else {
                let configuration = std::fs::read_to_string(linked.root.join(moved))?;
                std::fs::write(
                    linked.root.join(moved),
                    format!("{configuration}\n[source]\nexclude = [\"notes.rs\"]\n"),
                )?;
            }

            prepare_discovered_workspace(&linked, initial).await?;

            let published = Arc::clone(&linked.published.read().await.current);
            assert!(published.preparation.is_none(), "{moved}: published");
            assert_eq!(
                published.configuration.file_state,
                configuration_file_state(&linked.root),
                "{moved}"
            );
            let index = held(&linked).await;
            assert!(lies_over(&index, &held(&main).await), "{moved}");
            assert!(index.symbols("notes")?.is_empty(), "{moved}");
            assert!(!index.symbols("cedar")?.is_empty(), "{moved}");
            assert_eq!(
                rebuilt(&linked, build_workspace_candidate).await?,
                RebuildOutcome::Unchanged,
                "{moved}: the whole capture owed finds the tree as it was built"
            );
        }
        Ok(())
    }

    /// The main checkout commits a language selection the worktree's own `rift.toml` does
    /// not hold, so the worktree refuses the new base. It stays over the one it holds, and
    /// the next edit of one file reads and parses that file alone.
    #[tokio::test]
    async fn a_worktree_that_refused_a_base_reads_one_file_for_the_next_edit() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        assert!(lies_over(held(&linked).await.as_ref(), &first));

        let configuration = std::fs::read_to_string(main.root.join("rift.toml"))?;
        std::fs::write(
            main.root.join("rift.toml"),
            format!("{configuration}\n[languages.typescript]\nenabled = false\n"),
        )?;
        commit_all(&main.root, "leave TypeScript out");
        let asked = linked.validation.observed_epoch();
        main.validation.observe_whole_workspace()?;
        assert_eq!(
            rebuilt(&main, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        drops_the_offered_base(&linked, asked).await?;
        let before = held(&linked).await;
        assert!(
            lies_over(&before, &first),
            "the worktree keeps the base it holds"
        );

        let edited = ProjectPath::new("wide.rs")?;
        std::fs::write(
            linked.root.join(edited.as_str()),
            "pub fn wide() {}\npub fn maple() {}\n",
        )?;
        linked.validation.observe_paths([edited.clone()])?;
        let covered = published_change_set(&linked).await?;
        let ChangeSet::Incremental(changes) = &covered else {
            return Err(format!("the edit reads the whole workspace: {covered:?}").into());
        };
        assert_eq!(changes.paths().collect::<Vec<_>>(), [&edited]);
        let after = held(&linked).await;
        assert!(!after.symbols("maple")?.is_empty(), "the edit is published");
        assert_eq!(
            after.sources_shared_with(&before),
            before.file_count() - 1,
            "one file is parsed"
        );
        Ok(())
    }

    /// Dates every source of the linked worktree past the index Git wrote and past every
    /// boundary of a read, so that no stat proves one: only its text tells that it is the main
    /// checkout's. `rift.toml` keeps its time, because the served checkout accepted that file
    /// under it.
    fn leave_unproven(linked: &IndexSupervisorContext) -> TestResult {
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        let named = ["lib.rs", "wide.rs"].map(str::to_owned);
        let extra = (0..24).map(|number| format!("extra{number}.rs"));
        for file in named.into_iter().chain(extra) {
            std::fs::File::options()
                .write(true)
                .open(linked.root.join(file))?
                .set_modified(later)?;
        }
        Ok(())
    }

    /// Asserts that `context` publishes what a build of its tree from nothing does.
    async fn assert_answers_as_built_from_nothing(context: &IndexSupervisorContext) -> TestResult {
        let current = Arc::clone(&context.published.read().await.current);
        let published = with_read_context(&context.root, current)?;
        let cold = stable_candidate(&context.root, 0)?;
        assert_eq!(published_facts(&published)?, published_facts(&cold)?);
        Ok(())
    }

    /// A named file that became a pipe can no longer be read as a file, so the worktree reads
    /// every file. The file edited in the same step is published, and the others stay the
    /// main checkout's.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_replaced_by_a_pipe_beside_an_edit_has_the_worktree_read_whole() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        leave_unproven(&linked)?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        assert!(lies_over(held(&linked).await.as_ref(), &first));

        let pipe = linked.root.join("extra10.rs");
        std::fs::remove_file(&pipe)?;
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRUSR)?;
        std::fs::write(linked.root.join("wide.rs"), "pub fn maple() {}\n")?;
        linked.validation.observe_paths([
            ProjectPath::new("extra10.rs")?,
            ProjectPath::new("wide.rs")?,
        ])?;
        let covered = published_change_set(&linked).await?;

        assert_eq!(covered, ChangeSet::Full);
        let after = held(&linked).await;
        assert!(after.symbols("extra10")?.is_empty(), "a pipe is no source");
        assert!(!after.symbols("maple")?.is_empty(), "the edit is read");
        assert!(lies_over(&after, &first));
        assert_eq!(
            after.sources_shared_with(&first),
            first.file_count() - 3,
            "extra10.rs, lib.rs and wide.rs differ"
        );
        assert_answers_as_built_from_nothing(&linked).await
    }

    /// A whole capture meets a base derived under another language selection before the
    /// comparison does. The worktree refuses it, reads every file over the base it holds, and
    /// publishes the file edited in the same step.
    #[tokio::test]
    async fn a_whole_capture_that_refuses_a_base_publishes_the_edit_beside_it() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        // The comparisons wait for this turn, so the capture alone decides on the base.
        let peers = linked.peers.clone().ok_or("served beside a peer")?;
        let _folding = peers
            .folding_turn(&linked.root)
            .await
            .ok_or("the worktree is served")?;
        leave_unproven(&linked)?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        assert!(lies_over(held(&linked).await.as_ref(), &first));

        let configuration = std::fs::read_to_string(main.root.join("rift.toml"))?;
        std::fs::write(
            main.root.join("rift.toml"),
            format!("{configuration}\n[languages.typescript]\nenabled = false\n"),
        )?;
        let other = stable_candidate(&main.root, 1)?
            .reads
            .workspace_index_handle();
        linked
            .validation
            .set_rebase_target(rift_index::WorkspaceBase::new(None, other));
        std::fs::write(linked.root.join("wide.rs"), "pub fn maple() {}\n")?;
        linked.validation.observe_whole_workspace()?;
        let covered = published_change_set(&linked).await?;

        assert_eq!(covered, ChangeSet::Full);
        assert!(linked.validation.rebase_target().is_none());
        let after = held(&linked).await;
        assert!(!after.symbols("maple")?.is_empty(), "the edit is read");
        assert!(lies_over(&after, &first), "the worktree keeps its base");
        assert_eq!(
            after.sources_shared_with(&first),
            first.file_count() - 2,
            "lib.rs and wide.rs differ"
        );
        assert_answers_as_built_from_nothing(&linked).await
    }

    /// A whole capture meets the main checkout's base before the comparison does, in a
    /// worktree with a whole index of its own that is too far from that base to give it up.
    /// The base is dropped, every file is read over the worktree's own index, and the file
    /// edited in the same step is published.
    #[tokio::test]
    async fn a_whole_capture_that_drops_a_far_base_publishes_the_edit_beside_it() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        // The comparisons wait for this turn, so the capture alone decides on the base.
        let peers = linked.peers.clone().ok_or("served beside a peer")?;
        let _folding = peers
            .folding_turn(&linked.root)
            .await
            .ok_or("the worktree is served")?;
        for number in 0..9 {
            std::fs::write(
                linked.root.join(format!("extra{number}.rs")),
                format!("pub fn moved{number}() {{}}\n"),
            )?;
        }
        leave_unproven(&linked)?;
        prepare_initial_workspace(&linked).await?;
        let own = held(&linked).await;
        assert!(own.base().is_none(), "prepared before the main checkout");
        edit(&linked, "extra10.rs", "pub fn moved10() {}\n").await?;
        assert!(lies_over(held(&linked).await.as_ref(), &own));
        prepare_initial_workspace(&main).await?;
        assert!(linked.validation.rebase_target().is_some());

        // With `lib.rs` 12 of the 27 files differ from the main checkout's: fewer than half,
        // and more than the three eighths that bring a whole index back over it.
        std::fs::write(linked.root.join("wide.rs"), "pub fn maple() {}\n")?;
        linked.validation.observe_whole_workspace()?;
        let covered = published_change_set(&linked).await?;

        assert_eq!(covered, ChangeSet::Full);
        assert!(linked.validation.rebase_target().is_none());
        let after = held(&linked).await;
        assert!(!after.symbols("maple")?.is_empty(), "the edit is read");
        assert!(lies_over(&after, &own), "the worktree keeps its own index");
        assert_eq!(
            after.sources_shared_with(&own),
            own.file_count() - 2,
            "extra10.rs and wide.rs differ"
        );
        assert_answers_as_built_from_nothing(&linked).await
    }

    /// A commit lands after the main checkout read only part of its files.
    /// Only the retry at the new `HEAD` may publish or offer a base.
    #[tokio::test]
    async fn a_capture_crossing_a_head_move_offers_only_the_complete_publication() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        assert!(lies_over(held(&linked).await.as_ref(), &first));
        let asked = linked.validation.observed_epoch();

        std::fs::write(main.root.join("wide.rs"), "pub fn maple() {}\n")?;
        main.validation.observe_whole_workspace()?;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorded = Arc::clone(&attempts);
        let observing = Arc::clone(&linked.validation);
        let capture = move |root: &Path, limits, request: &RebuildRequest| {
            assert_eq!(observing.observed_epoch(), asked, "no partial offer");
            let previous = request.previous.as_ref().expect("published main checkout");
            assert!(std::ptr::eq(
                previous.reads.workspace_index(),
                first.as_ref()
            ));
            let candidate = build_workspace_candidate(root, limits, request)?;
            if recorded.fetch_add(1, Ordering::SeqCst) == 0 {
                std::fs::write(root.join("fresh.rs"), "pub fn fresh() {}\n")
                    .expect("the commit's last file is written after the capture");
                commit_all(root, "main moves");
            }
            Ok(candidate)
        };
        assert_eq!(rebuilt(&main, capture).await?, RebuildOutcome::Published);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        let complete = held(&main).await;
        for name in ["maple", "fresh"] {
            assert_eq!(complete.symbols(name)?.len(), 1);
        }
        assert_linked_rebases(&main, &linked, asked).await
    }

    /// The events of a commit arrive one by one, so a capture that starts at the new `HEAD`
    /// can name a part of its files. Its publication is no base for the worktree; the one
    /// that holds every file the commit moved is.
    #[tokio::test]
    async fn a_publication_of_named_paths_at_a_new_head_is_replaced_by_the_complete_one()
    -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let asked = linked.validation.observed_epoch();

        std::fs::write(main.root.join("wide.rs"), "pub fn maple() {}\n")?;
        std::fs::write(main.root.join("fresh.rs"), "pub fn fresh() {}\n")?;
        commit_all(&main.root, "main moves");
        main.validation
            .observe_paths([ProjectPath::new("wide.rs")?])?;
        assert_eq!(
            rebuilt(&main, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        assert!(held(&main).await.symbols("fresh")?.is_empty());
        assert_eq!(
            linked.validation.observed_epoch(),
            asked,
            "a capture of named paths is no new base"
        );
        assert_rebases_onto_the_complete_publication(&main, &linked).await
    }

    /// Runs the rebuild the main checkout owes at its new `HEAD`, once its commits were
    /// compared as a supervisor's turn compares them, then the rebuild the linked worktree
    /// owes after it: the worktree lies over the publication that holds
    /// `fresh.rs`.
    async fn assert_rebases_onto_the_complete_publication(
        main: &IndexSupervisorContext,
        linked: &IndexSupervisorContext,
    ) -> TestResult {
        let asked = linked.validation.observed_epoch();
        compare_commits(main).await?;
        assert_eq!(
            rebuilt(main, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        assert!(!held(main).await.symbols("fresh")?.is_empty());
        assert_linked_rebases(main, linked, asked).await
    }

    async fn assert_linked_rebases(
        main: &IndexSupervisorContext,
        linked: &IndexSupervisorContext,
        asked: u64,
    ) -> TestResult {
        let complete = offered_base(main, linked, asked).await?;
        assert!(!complete.symbols("fresh")?.is_empty());
        assert_eq!(
            rebuilt(linked, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        assert!(lies_over(held(linked).await.as_ref(), &complete));
        Ok(())
    }

    /// The index the main checkout offers after a whole capture at a new `HEAD`, once the
    /// worktree was asked to rebase past the epoch `asked`: its publication when that holds
    /// every file, else the one its edits were folded into, which it publishes in its place.
    async fn offered_base(
        main: &IndexSupervisorContext,
        linked: &IndexSupervisorContext,
        asked: u64,
    ) -> TestResult<Arc<WorkspaceIndex>> {
        let published = held(main).await;
        let main_epoch = main.published.read().await.current.epoch;
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while linked.validation.observed_epoch() <= asked
                || (published.base().is_some() && main.validation.observed_epoch() <= main_epoch)
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "the new HEAD asks the worktree to rebase")?;
        if published.base().is_none() {
            return Ok(published);
        }
        assert_eq!(
            rebuilt(main, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        let folded = held(main).await;
        assert!(folded.base().is_none(), "main publishes its folded index");
        Ok(folded)
    }

    /// An edit of the main checkout holds the edited file alone and shares its last whole
    /// index with the worktree, which is not asked to rebase.
    #[tokio::test]
    async fn an_edit_of_main_lies_over_the_index_the_worktrees_share() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        let asked = linked.validation.observed_epoch();
        for name in ["maple", "birch"] {
            std::fs::write(main.root.join("wide.rs"), format!("pub fn {name}() {{}}\n"))?;
            main.validation
                .observe_paths([ProjectPath::new("wide.rs")?])?;
            assert_eq!(
                rebuilt(&main, build_workspace_candidate).await?,
                RebuildOutcome::Published
            );
            let edited = held(&main).await;
            assert!(lies_over(&edited, &first));
            assert_eq!(edited.own_file_count(), 1);
            assert!(!edited.symbols(name)?.is_empty());
            assert!(edited.symbols("wide")?.is_empty());
        }
        assert_eq!(linked.validation.observed_epoch(), asked);
        assert!(lies_over(held(&linked).await.as_ref(), &first));
        Ok(())
    }

    /// The main checkout's uncommitted edits are folded for itself alone, and the fold of a
    /// commit that another one followed builds nothing.
    #[tokio::test]
    async fn a_fold_of_edits_asks_main_alone_and_one_of_an_older_commit_nobody() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        std::fs::write(main.root.join("wide.rs"), "pub fn maple() {}\n")?;
        main.validation
            .observe_paths([ProjectPath::new("wide.rs")?])?;
        assert_eq!(
            rebuilt(&main, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        let peers = main
            .peers
            .clone()
            .ok_or("main serves beside its worktree")?;
        let epochs = || [&main, &linked].map(|context| context.validation.observed_epoch());

        let before = epochs();
        peers
            .clone()
            .fold(
                main.root.clone(),
                Some("an older commit".to_owned()),
                main.lanes.gate.clone(),
                None,
            )
            .await;
        assert_eq!(epochs(), before);

        let edited = held(&main).await;
        fold(&main).await?;
        assert!(epochs()[0] > before[0], "main is asked to take the fold");
        assert_eq!(epochs()[1], before[1], "the worktree is not");
        assert_eq!(
            rebuilt(&main, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        let folded = held(&main).await;
        assert!(folded.base().is_none());
        assert!(folded.edits_prepared(), "the next edit builds no table");
        assert!(folded.uses_prepared(), "the next edge read builds no table");
        assert_eq!(folded.tree_revision(), edited.tree_revision());
        assert!(!folded.symbols("maple")?.is_empty());
        assert!(lies_over(held(&linked).await.as_ref(), &first));

        edit(&main, "wide.rs", "pub fn birch() {}\n").await?;
        let next = held(&main).await;
        assert!(lies_over(&next, &folded));
        assert_eq!(next.own_file_count(), 1);
        Ok(())
    }

    /// Folds the edits `context` publishes, as the background does.
    async fn fold(context: &IndexSupervisorContext) -> TestResult {
        let peers = context.peers.clone().ok_or("served beside a peer")?;
        let gate = context.lanes.gate.clone();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            peers.fold(context.root.clone(), None, gate, None),
        )
        .await?;
        Ok(())
    }

    /// Writes `path` in the checkout and publishes that edit.
    async fn edit(context: &IndexSupervisorContext, path: &str, text: &str) -> TestResult {
        std::fs::write(context.root.join(path), text)?;
        context
            .validation
            .observe_paths([ProjectPath::new(path)?])?;
        assert_eq!(
            rebuilt(context, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        Ok(())
    }

    /// An edit of a setting the index does not read moves the text of `rift.toml` alone, in the
    /// main checkout and in a worktree that has a `rift.toml` of its own.
    #[tokio::test]
    async fn an_edited_configuration_is_the_one_file_a_checkout_reads() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        let path = ProjectPath::new("rift.toml")?;
        let committed = std::fs::read_to_string(main.root.join(path.as_str()))?;
        // The worktree holds its own `lib.rs` beside the edited file.
        for (context, own_files, settings) in [(&main, 1, [2, 16]), (&linked, 2, [3, 8])] {
            for workers in settings {
                let text = format!("{committed}[server]\nlimits.cpu = {workers}\n");
                let before = held(context).await;
                edit(context, path.as_str(), &text).await?;
                let after = held(context).await;
                let file = after.text_file(&path).ok_or("the file is indexed")?;
                assert_eq!(file.content(), text);
                assert!(lies_over(&after, &first), "{workers}");
                assert_eq!(after.own_file_count(), own_files, "{workers}");
                assert!(
                    after.sources_shared_with(&before) + 1 >= before.file_count(),
                    "{workers}: no other file is parsed"
                );
            }
        }
        let base = first.text_file(&path).ok_or("the file is indexed")?;
        assert_eq!(base.content(), committed, "the shared index is unchanged");
        Ok(())
    }

    /// Removes `path` from the checkout and publishes that edit.
    async fn remove(context: &IndexSupervisorContext, path: &str) -> TestResult {
        std::fs::remove_file(context.root.join(path))?;
        context
            .validation
            .observe_paths([ProjectPath::new(path)?])?;
        assert_eq!(
            rebuilt(context, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        Ok(())
    }

    /// [`Checkouts`] that write the search store they share, each through a lane of its own
    /// that runs one write at a time.
    struct WritingCheckouts {
        checkouts: Checkouts,
        /// The one permit of each lane's writes. A case that holds it keeps the running write
        /// from its rows.
        permits: [CollectionLane; 2],
        _stores: tempfile::TempDir,
    }

    impl WritingCheckouts {
        /// Both checkouts prepared, with their first publication written.
        async fn prepared() -> TestResult<Self> {
            let mut checkouts = Checkouts::served()?;
            let stores = tempfile::tempdir()?;
            let mut permits = Vec::new();
            for (name, context) in [
                ("main", &mut checkouts.main),
                ("linked", &mut checkouts.linked),
            ] {
                let directory = stores.path().join(name);
                std::fs::create_dir(&directory)?;
                let index = SearchIndex::open(&directory, LexicalIndexLimits::default()).await?;
                let collection = WorkerLanes::isolated(1).collection;
                context.lexical = Some(LexicalLane::spawn(
                    Arc::new(index),
                    collection.clone(),
                    context.validation.cancellation.clone(),
                    Arc::from(rift_analysis::analyzer_revision().0),
                ));
                permits.push(collection);
            }
            for context in [&checkouts.main, &checkouts.linked] {
                prepare_initial_workspace(context).await?;
                assert_store_holds_a_whole_build(context, &["wide", "extra9"], &["maple"]).await?;
            }
            Ok(Self {
                checkouts,
                permits: permits
                    .try_into()
                    .map_err(|_| "each checkout has one lane")?,
                _stores: stores,
            })
        }

        /// Each checkout with the permit of its writes.
        fn each(&self) -> [(&IndexSupervisorContext, &CollectionLane); 2] {
            let [main, linked] = &self.permits;
            [
                (&self.checkouts.main, main),
                (&self.checkouts.linked, linked),
            ]
        }
    }

    fn lane_of(context: &IndexSupervisorContext) -> TestResult<&LexicalLane> {
        Ok(context.lexical.as_ref().ok_or("the checkout writes")?)
    }

    /// The revision of the tree the checkout publishes now.
    async fn published_revision(context: &IndexSupervisorContext) -> String {
        let current = Arc::clone(&context.published.read().await.current);
        current.reads.tree_revision().to_owned()
    }

    /// The names the edits below declare or remove, words every file holds, and a phrase.
    const SEARCHED: &[&str] = &[
        "alder",
        "aspen",
        "birch",
        "elder",
        "extra",
        "extra0",
        "extra1",
        "extra9",
        "fresh",
        "lib",
        "maple",
        "wide",
        "willow",
        "pub fn",
        "\"pub fn\"",
    ];

    /// For each searched word, the rows of a precise and of a broad query and the file rows.
    type WrittenRows = BTreeMap<&'static str, [Vec<String>; 3]>;

    /// What the shared store holds under `policy` for the tree `published` serves: for each
    /// word of [`SEARCHED`] the rows of a precise and of a broad query, best first, and the
    /// file rows that hold it.
    fn stored_rows(published: &PublishedWorkspace, policy: &str) -> TestResult<WrittenRows> {
        let view = published
            .reads
            .repository_generation(policy)?
            .ok_or("the shared store holds the published revision")?;
        let mut rows = BTreeMap::new();
        for word in SEARCHED {
            let query = ParsedQuery::parse(word)?;
            let ranked = |phase| -> TestResult<Vec<String>> {
                let input = view.search_lexical(&query, phase, None)?.into_input();
                Ok(input.order().iter().map(|row| format!("{row:?}")).collect())
            };
            let frequencies = view.lexical_frequencies(&BodyTerms::of(&query))?;
            rows.insert(
                *word,
                [
                    ranked(QueryPhase::Precise)?,
                    ranked(QueryPhase::Broad)?,
                    vec![format!("{frequencies:?}")],
                ],
            );
        }
        Ok(rows)
    }

    /// The rows the lane wrote for `published`, then those written from a build of every file
    /// at `root`, under a policy of its own.
    fn written_and_built(
        root: &Path,
        published: &PublishedWorkspace,
    ) -> TestResult<[WrittenRows; 2]> {
        const BUILT: &str = "built whole";
        let analyzer = rift_analysis::analyzer_revision().0;
        let followed = derivation_revision(&analyzer, &published.configuration);
        let whole = stable_candidate(root, 0)?;
        let bounds = RepositoryLexicalBounds {
            unit_bytes_max: usize::try_from(LexicalIndexLimits::default().unit_bytes_max())?,
        };
        let visibility = whole.configuration.source_visibility();
        assert!(whole.reads.publish_repository_generation(
            BUILT,
            bounds,
            true,
            None,
            (&visibility, 1),
            &|| false
        )?);
        Ok([
            stored_rows(published, &followed)?,
            stored_rows(&whole, BUILT)?,
        ])
    }

    /// Waits for the write of the tree `context` publishes, then asserts that the shared store
    /// holds the rows a whole build of the same files writes: some for each word of `found`,
    /// and none for one of `gone`.
    async fn assert_store_holds_a_whole_build(
        context: &IndexSupervisorContext,
        found: &[&str],
        gone: &[&str],
    ) -> TestResult {
        let published = Arc::clone(&context.published.read().await.current);
        let revision = published.reads.tree_revision();
        let settled = LexicalCommitState::Settled;
        commit_state_within_bound(lane_of(context)?, revision, settled).await?;
        let root = context.root.clone();
        let [written, built] = tokio::task::spawn_blocking(move || {
            written_and_built(&root, &published).map_err(|error| error.to_string())
        })
        .await??;
        assert_eq!(written, built, "{}", context.root.display());
        for (words, is_found) in [(found, true), (gone, false)] {
            for word in words {
                let [precise, ..] = written.get(word).ok_or("the word is searched")?;
                assert_eq!(!precise.is_empty(), is_found, "{word}: {precise:?}");
            }
        }
        Ok(())
    }

    /// Edits published while a write runs merge into one write behind it: a file changed again,
    /// a removed file, one removed and written anew, and a new file written twice. The store
    /// then holds the last text of each, for the checkout that made them and for the other.
    #[tokio::test]
    async fn edits_merged_behind_a_running_write_store_their_last_text() -> TestResult {
        let writing = WritingCheckouts::prepared().await?;
        let found = ["birch", "aspen", "elder", "willow"];
        let gone = ["maple", "alder", "extra9"];
        for (context, permits) in writing.each() {
            let running = permits
                .admit("a held write", &CancellationToken::new())
                .await?;
            edit(context, "wide.rs", "pub fn maple() {}\n").await?;
            let first = published_revision(context).await;
            running_within_bound(lane_of(context)?, &first).await?;

            edit(context, "extra0.rs", "pub fn birch() {}\n").await?;
            remove(context, "extra1.rs").await?;
            edit(context, "extra1.rs", "pub fn aspen() {}\n").await?;
            remove(context, "extra9.rs").await?;
            edit(context, "fresh.rs", "pub fn alder() {}\n").await?;
            edit(context, "fresh.rs", "pub fn elder() {}\n").await?;
            edit(context, "wide.rs", "pub fn willow() {}\n").await?;
            assert_eq!(
                lane_of(context)?.commit_state(&first),
                LexicalCommitState::Committing,
                "the first write still runs"
            );
            drop(running);
            assert_store_holds_a_whole_build(context, &found, &gone).await?;
        }
        let main = &writing.checkouts.main;
        assert_store_holds_a_whole_build(main, &found, &gone).await
    }

    /// A checkout takes another base between two edits, while the write of the first one runs:
    /// the main checkout the fold of its own edits, the worktree the publication of a commit.
    /// Neither moves a file, so the second edit is stored over the first.
    #[tokio::test]
    async fn an_edit_over_another_base_is_stored_over_the_one_before() -> TestResult {
        let writing = WritingCheckouts::prepared().await?;
        let [(main, main_permits), (linked, linked_permits)] = writing.each();
        let running = main_permits
            .admit("a held write", &CancellationToken::new())
            .await?;
        edit(main, "wide.rs", "pub fn maple() {}\n").await?;
        running_within_bound(lane_of(main)?, &published_revision(main).await).await?;
        fold(main).await?;
        assert_eq!(
            rebuilt(main, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        assert!(held(main).await.base().is_none(), "main holds its fold");
        edit(main, "extra0.rs", "pub fn birch() {}\n").await?;
        drop(running);
        assert_store_holds_a_whole_build(main, &["maple", "birch"], &["aspen"]).await?;

        let running = linked_permits
            .admit("a held write", &CancellationToken::new())
            .await?;
        edit(linked, "wide.rs", "pub fn aspen() {}\n").await?;
        running_within_bound(lane_of(linked)?, &published_revision(linked).await).await?;
        std::fs::write(main.root.join("fresh.rs"), "pub fn fresh() {}\n")?;
        commit_all(&main.root, "main moves");
        main.validation.observe_whole_workspace()?;
        assert_rebases_onto_the_complete_publication(main, linked).await?;
        edit(linked, "extra0.rs", "pub fn elder() {}\n").await?;
        drop(running);
        let gone = ["maple", "birch", "fresh"];
        assert_store_holds_a_whole_build(linked, &["aspen", "elder"], &gone).await?;
        assert_store_holds_a_whole_build(main, &["maple", "birch", "fresh"], &["elder"]).await
    }

    /// Two writes fail, one of them of a removed file. The write of the next edit stores what
    /// they left out.
    #[tokio::test]
    async fn the_write_after_failed_ones_stores_their_edits() -> TestResult {
        let writing = WritingCheckouts::prepared().await?;
        for (context, permits) in writing.each() {
            let lane = lane_of(context)?;
            permits
                .refuse_work
                .store(true, std::sync::atomic::Ordering::Relaxed);
            edit(context, "wide.rs", "pub fn maple() {}\n").await?;
            owed_within_bound(lane, &published_revision(context).await).await?;
            remove(context, "extra9.rs").await?;
            owed_within_bound(lane, &published_revision(context).await).await?;
            permits
                .refuse_work
                .store(false, std::sync::atomic::Ordering::Relaxed);

            edit(context, "extra0.rs", "pub fn birch() {}\n").await?;
            assert_store_holds_a_whole_build(context, &["maple", "birch"], &["extra9"]).await?;
            assert!(!lane.owes_whole());
        }
        Ok(())
    }

    /// The main checkout publishes a source edit and a manifest while its earlier edit is
    /// folded. Neither is lost: the next edit lies over the fold and holds all three files.
    #[tokio::test]
    async fn edits_published_during_a_fold_lie_over_it_with_the_next_one() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        let first = held(&main).await;
        edit(&main, "wide.rs", "pub fn maple() {}\n").await?;
        let folded = Arc::new(held(&main).await.folded(&|| false)?);

        edit(&main, "extra0.rs", "pub fn birch() {}\n").await?;
        let manifest = "[package]\nname = \"example\"\nversion = \"0.1.0\"\n";
        edit(&main, "Cargo.toml", manifest).await?;
        main.validation.take_base(first, Arc::clone(&folded))?;

        edit(&main, "extra1.rs", "pub fn cedar() {}\n").await?;
        let next = held(&main).await;
        assert!(lies_over(&next, &folded));
        for name in ["maple", "birch", "cedar"] {
            assert!(!next.symbols(name)?.is_empty(), "{name}");
        }
        // The name `extra1` begins the names of ten other files too.
        for name in ["wide", "extra0", "extra1"] {
            let file = format!("{name}.rs");
            let former = next.symbols(name)?;
            assert!(
                former
                    .iter()
                    .all(|found| found.file.path().as_str() != file),
                "{name}"
            );
        }
        assert!(
            next.file_count() > folded.file_count(),
            "the manifest is held"
        );
        Ok(())
    }

    /// A read asks for the rebuild of an edit while the edits before it are folded, and the
    /// fold ends while that rebuild runs. The rebuild publishes, answers for all that was
    /// observed, and the fold is still owed: the next build takes it and reads no file.
    #[tokio::test]
    async fn a_fold_that_ends_during_a_build_is_taken_by_the_next_one() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        let first = held(&main).await;
        edit(&main, "wide.rs", "pub fn maple() {}\n").await?;
        let folded = Arc::new(held(&main).await.folded(&|| false)?);

        std::fs::write(main.root.join("extra0.rs"), "pub fn birch() {}\n")?;
        main.validation
            .observe_read_paths([ProjectPath::new("extra0.rs")?])?;
        let validation = Arc::clone(&main.validation);
        let (found, laid) = (Arc::clone(&first), Arc::clone(&folded));
        let outcome = rebuilt(
            &main,
            move |root: &Path, limits, request: &RebuildRequest| {
                let candidate = build_workspace_candidate(root, limits, request)?;
                validation.take_base(Arc::clone(&found), Arc::clone(&laid))?;
                Ok(candidate)
            },
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let current = Arc::clone(&main.published.read().await.current);
        assert_eq!(current.epoch, main.validation.observed_epoch());
        assert!(lies_over(current.reads.workspace_index(), &first));
        assert!(main.validation.owes_base(&current));

        assert_eq!(
            rebuilt(&main, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        let current = Arc::clone(&main.published.read().await.current);
        let next = current.reads.workspace_index();
        assert!(lies_over(next, &folded));
        assert!(!main.validation.owes_base(&current));
        for name in ["maple", "birch"] {
            assert!(!next.symbols(name)?.is_empty(), "{name}");
        }
        Ok(())
    }

    /// The fold of a tree that lost a package matches the disk, so the checkout takes it and
    /// answers for the observation that announced it.
    #[tokio::test]
    async fn a_checkout_that_lost_a_package_takes_its_fold() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        let package = main.root.join("beta");
        std::fs::create_dir_all(package.join("src"))?;
        std::fs::write(
            package.join("Cargo.toml"),
            "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        std::fs::write(package.join("src/lib.rs"), "pub fn deep() {}\n")?;
        prepare_initial_workspace(&main).await?;
        let first = held(&main).await;

        std::fs::remove_dir_all(&package)?;
        main.validation.observe_paths([
            ProjectPath::new("beta/Cargo.toml")?,
            ProjectPath::new("beta/src/lib.rs")?,
        ])?;
        assert_eq!(
            rebuilt(&main, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        let current = held(&main).await;
        assert!(lies_over(&current, &first));
        let folded = Arc::new(current.folded(&|| false)?);
        main.validation.take_base(first, Arc::clone(&folded))?;
        assert_eq!(
            rebuilt(&main, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        assert!(Arc::ptr_eq(&held(&main).await, &folded));
        Ok(())
    }

    /// A whole capture lies over the base the publication before it did and takes no fold, so
    /// a fold that ended before it is still owed: the next build takes it and reads no file.
    #[tokio::test]
    async fn a_whole_capture_leaves_a_finished_fold_to_the_next_build() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        std::fs::write(
            main.root.join("pyproject.toml"),
            "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n",
        )?;
        std::fs::create_dir(main.root.join("beacon"))?;
        std::fs::write(
            main.root.join("beacon/__init__.py"),
            "def serve():\n    return 1\n",
        )?;
        prepare_initial_workspace(&main).await?;
        let first = held(&main).await;
        edit(&main, "wide.rs", "pub fn maple() {}\n").await?;
        let folded = Arc::new(held(&main).await.folded(&|| false)?);
        main.validation
            .take_base(Arc::clone(&first), Arc::clone(&folded))?;

        // An import root that appears moves no file and asks for the whole workspace.
        std::fs::create_dir(main.root.join("src"))?;
        main.validation.observe_whole_workspace()?;
        let whole = Arc::new(AtomicBool::new(false));
        let recorded = Arc::clone(&whole);
        let capture = move |root: &Path, limits, request: &RebuildRequest| {
            let candidate = build_workspace_candidate(root, limits, request)?;
            if let WorkspaceCandidate::Stable { change_set, .. } = &candidate {
                recorded.store(matches!(change_set, ChangeSet::Full), Ordering::SeqCst);
            }
            Ok(candidate)
        };
        assert_eq!(rebuilt(&main, capture).await?, RebuildOutcome::Published);
        assert!(whole.load(Ordering::SeqCst));
        let current = Arc::clone(&main.published.read().await.current);
        assert!(lies_over(current.reads.workspace_index(), &first));
        assert!(main.validation.owes_base(&current));

        assert_eq!(
            rebuilt(&main, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        let current = Arc::clone(&main.published.read().await.current);
        let next = current.reads.workspace_index();
        assert!(lies_over(next, &folded));
        assert!(!main.validation.owes_base(&current));
        assert!(!next.symbols("maple")?.is_empty());
        Ok(())
    }

    /// The edits of a worktree that lie over its own whole index are folded for it as the
    /// main checkout's are.
    #[tokio::test]
    async fn a_worktree_over_its_own_whole_index_takes_the_fold_of_its_edits() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main: _main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&linked).await;
        edit(&linked, "wide.rs", "pub fn maple() {}\n").await?;
        assert!(lies_over(held(&linked).await.as_ref(), &first));

        fold(&linked).await?;
        assert_eq!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        let folded = held(&linked).await;
        assert!(folded.base().is_none());
        assert!(!folded.symbols("maple")?.is_empty());
        Ok(())
    }

    /// Waits until `context` observed something past the epoch `asked`, then runs the
    /// rebuild it owes, which names no file.
    async fn takes_the_base_it_is_asked_for(
        context: &IndexSupervisorContext,
        asked: u64,
    ) -> TestResult<Arc<WorkspaceIndex>> {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while context.validation.observed_epoch() <= asked {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "the checkout is asked to take a base")?;
        assert_eq!(
            rebuilt(context, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        Ok(held(context).await)
    }

    /// Publishes what `context` observed under the epoch `asked`, then the base the
    /// background asks it to take.
    async fn publishes_and_takes_a_base(
        context: &IndexSupervisorContext,
        asked: u64,
    ) -> TestResult<Arc<WorkspaceIndex>> {
        assert_eq!(
            rebuilt(context, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while context.validation.observed_epoch() <= asked {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "the checkout is asked to take a base")?;
        assert_eq!(
            rebuilt(context, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        Ok(held(context).await)
    }

    /// A branch of 300 changed files stays an overlay in a worktree of 2,000 files, while the
    /// main checkout folds as many uncommitted edits.
    #[test]
    fn a_worktree_holds_its_difference_up_to_half_of_its_files() {
        assert!(300 <= resolved_files_max(false, 2_000));
        assert!(1_001 > resolved_files_max(false, 2_000));
        assert!(300 > resolved_files_max(true, 2_000));
    }

    /// A worktree gets a whole index of its own above half of its files, and keeps it while
    /// its difference moves around that limit. It gives it up at three eighths, and is not
    /// folded again before it passes a half.
    #[tokio::test]
    async fn a_worktree_around_the_limit_is_folded_once() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        assert_eq!(first.file_count(), 27, "26 Rust files and `rift.toml`");
        let moved = |number: usize| format!("pub fn moved{number}() {{}}\n");
        let shared = |number: usize| format!("pub fn extra{number}() {{}}\n");

        // With `lib.rs` 13 of the 27 files differ: the overlay stays.
        for number in 0..12 {
            edit(&linked, &format!("extra{number}.rs"), &moved(number)).await?;
        }
        assert!(lies_over(held(&linked).await.as_ref(), &first));

        std::fs::write(linked.root.join("extra12.rs"), moved(12))?;
        let asked = linked
            .validation
            .observe_paths([ProjectPath::new("extra12.rs")?])?;
        let whole = publishes_and_takes_a_base(&linked, asked).await?;
        assert!(whole.base().is_none(), "14 files are more than half");

        // At 13, 12 and 11 files the worktree keeps the index it has.
        let peers = linked.peers.clone().ok_or("served beside a peer")?;
        let gate = linked.lanes.gate.clone();
        for number in (10..=12).rev() {
            edit(&linked, &format!("extra{number}.rs"), &shared(number)).await?;
            let asked = linked.validation.observed_epoch();
            linked
                .validation
                .set_rebase_target(rift_index::WorkspaceBase::new(None, Arc::clone(&first)));
            peers
                .clone()
                .compared(linked.root.clone(), gate.clone())
                .await;
            drops_the_offered_base(&linked, asked).await?;
            assert!(lies_over(held(&linked).await.as_ref(), &whole));
        }

        // A whole capture that comes before the comparison goes by the same limit.
        linked
            .validation
            .set_rebase_target(rift_index::WorkspaceBase::new(None, Arc::clone(&first)));
        linked.validation.observe_whole_workspace()?;
        assert_ne!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Superseded
        );
        assert!(!lies_over(held(&linked).await.as_ref(), &first));
        assert!(linked.validation.rebase_target().is_none());

        edit(&linked, "extra9.rs", &shared(9)).await?;
        let asked = linked.validation.observed_epoch();
        linked
            .validation
            .set_rebase_target(rift_index::WorkspaceBase::new(None, Arc::clone(&first)));
        peers.compared(linked.root.clone(), gate).await;
        let near = takes_the_base_it_is_asked_for(&linked, asked).await?;
        assert!(lies_over(&near, &first), "10 files are three eighths");

        for number in 9..12 {
            edit(&linked, &format!("extra{number}.rs"), &moved(number)).await?;
        }
        let index = held(&linked).await;
        assert!(lies_over(&index, &first));
        assert_eq!(index.own_file_count(), 13);
        Ok(())
    }

    /// Writes the files of a branch far from the main checkout: more than `linked` has beside
    /// them.
    async fn switch_to_far_branch(linked: &IndexSupervisorContext) -> TestResult<Vec<ProjectPath>> {
        let branch = (0..=held(linked).await.file_count())
            .map(|number| ProjectPath::new(format!("branch{number}.rs")))
            .collect::<Result<Vec<_>, _>>()?;
        for (number, path) in branch.iter().enumerate() {
            std::fs::write(
                linked.root.join(path.as_str()),
                format!("pub fn branch{number}() {{}}\n"),
            )?;
        }
        Ok(branch)
    }

    /// Removes the files of `branch` and answers the epoch that observed it.
    fn switch_back(linked: &IndexSupervisorContext, branch: Vec<ProjectPath>) -> TestResult<u64> {
        for path in &branch {
            std::fs::remove_file(linked.root.join(path.as_str()))?;
        }
        Ok(linked.validation.observe_paths(branch)?)
    }

    /// A comparison that waits for the build of a branch switch has the turn of the folds when
    /// that build publishes. The fold it asks for follows the comparison, without another
    /// publication.
    #[tokio::test]
    async fn a_fold_asked_for_during_a_comparison_follows_it() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let peers = linked.peers.clone().ok_or("served beside a peer")?;
        let comparing = peers
            .folding_turn(&linked.root)
            .await
            .ok_or("the worktree is served")?;

        let branch = switch_to_far_branch(&linked).await?;
        let asked = linked.validation.observe_paths(branch)?;
        assert_eq!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        assert_eq!(linked.validation.observed_epoch(), asked);

        drop(comparing);
        let folded = takes_the_base_it_is_asked_for(&linked, asked).await?;
        assert!(folded.base().is_none());
        assert!(!folded.symbols("branch0")?.is_empty());
        Ok(())
    }

    /// A fold that waited goes by the present publication: a worktree that switched back
    /// meanwhile stays over the main checkout's index.
    #[tokio::test]
    async fn a_fold_that_waited_leaves_a_worktree_that_is_near_again() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        let peers = linked.peers.clone().ok_or("served beside a peer")?;
        let comparing = peers
            .folding_turn(&linked.root)
            .await
            .ok_or("the worktree is served")?;

        let branch = switch_to_far_branch(&linked).await?;
        linked.validation.observe_paths(branch.clone())?;
        assert_eq!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        assert!(peers.locked_awaiting_fold().contains(&linked.root));
        let asked = switch_back(&linked, branch)?;
        assert_eq!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );

        drop(comparing);
        let turn = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !peers.locked_awaiting_fold().is_empty() {
                tokio::task::yield_now().await;
            }
            // The task that waited has the turn until it ends.
            peers.folding_turn(&linked.root).await
        })
        .await?
        .ok_or("the worktree is served")?;
        drop(turn);
        assert_eq!(linked.validation.observed_epoch(), asked);
        assert!(lies_over(held(&linked).await.as_ref(), &first));
        Ok(())
    }

    /// A worktree that switched to a branch far from the main checkout gets a whole index of
    /// its own, over which an edit holds one file. Once it switched back it lies over the
    /// main checkout's index again.
    #[tokio::test]
    async fn a_worktree_far_from_the_main_checkout_is_folded_until_it_is_near_again() -> TestResult
    {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        assert!(lies_over(held(&linked).await.as_ref(), &first));

        let branch = switch_to_far_branch(&linked).await?;
        let asked = linked.validation.observe_paths(branch.clone())?;
        let folded = publishes_and_takes_a_base(&linked, asked).await?;
        assert!(folded.base().is_none());
        assert!(!folded.symbols("branch0")?.is_empty());

        edit(&linked, "wide.rs", "pub fn maple() {}\n").await?;
        let edited = held(&linked).await;
        assert!(lies_over(&edited, &folded));
        assert_eq!(edited.own_file_count(), 1);

        let asked = switch_back(&linked, branch)?;
        let near = publishes_and_takes_a_base(&linked, asked).await?;
        assert!(lies_over(&near, &first));
        assert_eq!(near.own_file_count(), 2, "lib.rs and wide.rs differ");
        assert!(!near.symbols("maple")?.is_empty());
        assert!(near.symbols("branch0")?.is_empty());
        Ok(())
    }

    /// Waits until the worktree `linked` was compared with the base offered to it and dropped
    /// it, without a rebuild after the epoch `asked`.
    async fn drops_the_offered_base(linked: &IndexSupervisorContext, asked: u64) -> TestResult {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while linked.validation.rebase_target().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "the comparison drops the base")?;
        assert_eq!(linked.validation.observed_epoch(), asked);
        Ok(())
    }

    /// A worktree that holds every file goes back to an overlay when the main checkout
    /// commits the files that kept them apart.
    #[tokio::test]
    async fn a_whole_worktree_near_the_main_checkouts_commit_becomes_an_overlay() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        let write_branch = |root: &Path| -> TestResult {
            for number in 0..40 {
                std::fs::write(
                    root.join(format!("branch{number}.rs")),
                    format!("pub fn branch{number}() {{}}\n"),
                )?;
            }
            Ok(())
        };
        write_branch(&linked.root)?;
        prepare_initial_workspace(&linked).await?;
        let asked = linked.validation.observed_epoch();
        prepare_initial_workspace(&main).await?;
        drops_the_offered_base(&linked, asked).await?;
        assert!(held(&linked).await.base().is_none());

        write_branch(&main.root)?;
        commit_all(&main.root, "main takes the branch");
        main.validation.observe_whole_workspace()?;
        assert_eq!(
            rebuilt(&main, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        let complete = offered_base(&main, &linked, asked).await?;
        assert_eq!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        let near = held(&linked).await;
        assert!(lies_over(&near, &complete));
        assert_eq!(near.own_file_count(), 1, "lib.rs differs");
        assert!(!near.symbols("cedar")?.is_empty());
        Ok(())
    }

    /// A worktree with a whole index of its own switches to a branch nearer to the main
    /// checkout. The switch moves too few files to fold them, and `HEAD` moved: the worktree
    /// lies over the main checkout's index again, without a commit there.
    #[tokio::test]
    async fn a_worktree_whose_head_moved_near_the_main_checkout_becomes_an_overlay() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        // Of the 27 files 15 differ with `lib.rs`, then 9.
        for number in 0..14 {
            std::fs::write(
                linked.root.join(format!("extra{number}.rs")),
                format!("pub fn moved{number}() {{}}\n"),
            )?;
        }
        commit_all(&linked.root, "a far branch");
        prepare_initial_workspace(&linked).await?;
        let asked = linked.validation.observed_epoch();
        prepare_initial_workspace(&main).await?;
        drops_the_offered_base(&linked, asked).await?;
        assert!(held(&linked).await.base().is_none());

        for number in 8..14 {
            std::fs::write(
                linked.root.join(format!("extra{number}.rs")),
                format!("pub fn extra{number}() {{}}\n"),
            )?;
        }
        commit_all(&linked.root, "a nearer branch");
        linked.validation.observe_git_control()?;
        compare_commits(&linked).await?;
        let asked = linked.validation.observed_epoch();
        let near = publishes_and_takes_a_base(&linked, asked).await?;
        assert!(lies_over(&near, &held(&main).await));
        assert_eq!(near.own_file_count(), 9);
        assert!(!near.symbols("moved0")?.is_empty());
        assert!(near.symbols("moved9")?.is_empty());
        Ok(())
    }

    /// Waits until the commit the checkout stands on is prepared, which is owed now.
    async fn prepares_its_commit(context: &IndexSupervisorContext) -> TestResult {
        let preparing = prepare_commit_behind(context).await;
        let preparing = preparing.ok_or("the commit is owed")?;
        tokio::time::timeout(std::time::Duration::from_secs(30), preparing).await??;
        assert!(prepare_commit_behind(context).await.is_none(), "it is held");
        Ok(())
    }

    /// Compares the files of `context` with `HEAD`, and answers whether that read the commit
    /// over the index in memory. It does not when the commit was prepared.
    async fn comparison_reads_the_commit(context: &IndexSupervisorContext) -> TestResult<bool> {
        let reads = Arc::clone(&context.published.read().await.current.reads);
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_index=info,rift_server=info")
            .install()?;
        compare_with_head(&context.root, &reads)?;
        drop(recorder);
        let records = drain.queued_records();
        Ok(records
            .iter()
            .any(|record| record.operation() == "index.commit_over"))
    }

    /// A long first write can occupy every blocking thread. The edit worker still
    /// captures the main checkout's commit and publishes the changed file.
    #[test]
    fn an_edit_captures_head_while_the_blocking_pool_is_busy() -> TestResult {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let checkouts = Checkouts::served()?;
            let main = &checkouts.main;
            prepare_initial_workspace(main).await?;
            let (release, held) = std::sync::mpsc::channel::<()>();
            let (started, waiting) = tokio::sync::oneshot::channel();
            let occupied = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = held.recv();
            });
            waiting.await?;
            std::fs::write(main.root.join("lib.rs"), "pub fn birch() {}\n")?;
            main.validation
                .observe_paths([ProjectPath::new("lib.rs")?])?;
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                rebuilt(main, build_workspace_candidate),
            )
            .await;
            drop(release);
            occupied.await?;
            assert_eq!(result??, RebuildOutcome::Published);
            Ok(())
        })
    }

    /// The main checkout prepares `HEAD` before a comparison asked for it. A linked worktree
    /// nobody asked about does after its first one.
    #[tokio::test]
    async fn head_is_prepared_for_the_first_comparison_of_the_main_checkout() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepares_its_commit(&main).await?;
        std::fs::write(main.root.join("lib.rs"), "pub fn birch() {}\n")?;
        main.validation
            .observe_paths([ProjectPath::new("lib.rs")?])?;
        rebuilt(&main, build_workspace_candidate).await?;
        assert!(
            !comparison_reads_the_commit(&main).await?,
            "the first comparison finds the commit prepared"
        );

        prepare_initial_workspace(&linked).await?;
        assert!(prepare_commit_behind(&linked).await.is_none());
        assert!(comparison_reads_the_commit(&linked).await?);
        commit_all(&linked.root, "the worktree moves");
        linked.validation.observe_git_control()?;
        compare_commits(&linked).await?;
        prepares_its_commit(&linked).await
    }

    /// The first question about a linked worktree wakes its supervisor, and the commit is
    /// prepared before the first comparison there. Later questions wake nobody.
    #[tokio::test]
    async fn head_of_a_worktree_is_prepared_after_its_first_question() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations: [_main_invalidations, mut invalidations],
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        assert!(prepare_commit_behind(&linked).await.is_none());
        while invalidations.try_recv().is_ok() {}

        linked.validation.note_question();
        assert!(invalidations.try_recv().is_ok(), "the supervisor is woken");
        prepares_its_commit(&linked).await?;
        assert!(!comparison_reads_the_commit(&linked).await?);
        linked.validation.note_question();
        assert!(invalidations.try_recv().is_err());
        Ok(())
    }

    /// A commit that cannot be read is tried once, and not again after an edit. A comparison
    /// that waits for it has it tried again.
    #[tokio::test]
    async fn a_commit_that_cannot_be_read_is_tried_again_for_a_comparison_alone() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepares_its_commit(&main).await?;
        rift_history::fixture::commit_missing_blob(&main.root, "lib.rs", "refs/heads/main");
        main.validation.observe_git_control()?;
        compare_commits(&main).await?;

        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_mcp=warn")
            .install()?;
        let trying = prepare_commit_behind(&main).await.ok_or("it is owed")?;
        tokio::time::timeout(std::time::Duration::from_secs(30), trying).await??;
        drop(recorder);
        let failures = drain.queued_records();
        let failures = failures
            .iter()
            .filter(|record| record.operation() == "index.prepare_commit");
        assert_eq!(failures.count(), 1);

        edit(&main, "wide.rs", "pub fn maple() {}\n").await?;
        assert!(prepare_commit_behind(&main).await.is_none());
        let reads = Arc::clone(&main.published.read().await.current.reads);
        let awaited = reads.await_commit();
        let trying = prepare_commit_behind(&main).await;
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            trying.ok_or("a comparison waits")?,
        )
        .await??;
        drop(awaited);
        Ok(())
    }

    /// The commit is prepared for the next comparison after a commit that moved no file, and
    /// after the checkout took its fold as its base.
    #[tokio::test]
    async fn head_is_prepared_after_a_commit_and_after_a_fold() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        edit(&main, "wide.rs", "pub fn maple() {}\n").await?;
        let reads = Arc::clone(&main.published.read().await.current.reads);
        compare_with_head(&main.root, &reads)?;
        assert!(prepare_commit_behind(&main).await.is_none(), "it is held");

        commit_all(&main.root, "main moves");
        main.validation.observe_git_control()?;
        compare_commits(&main).await?;
        prepares_its_commit(&main).await?;

        edit(&main, "lib.rs", "pub fn birch() {}\n").await?;
        fold(&main).await?;
        rebuilt(&main, build_workspace_candidate).await?;
        prepares_its_commit(&main).await
    }

    /// A file saved right after a commit is built while the commit is read: a comparison that
    /// waits for both waits for the longer one, not for one after the other.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_commit_is_read_beside_the_build_of_the_save_after_it() -> TestResult {
        const COMMIT_READ_MAX: std::time::Duration = std::time::Duration::from_secs(20);
        let Checkouts {
            _folders,
            _invalidations: [invalidations, _linked_invalidations],
            main,
            linked: _linked,
        } = Checkouts::served()?;
        let (root, published) = (main.root.clone(), Arc::clone(&main.published));
        let validation = Arc::clone(&main.validation);
        let head = |root: &Path| -> TestResult<String> {
            let repository = rift_history::Repository::open(root)?;
            Ok(repository.resolve("HEAD")?.commit_id())
        };

        let (capture, mut begun, release) = held_capture();
        let watcher = unwatched(&root, &validation)?;
        let supervisor = tokio::spawn(run_index_supervisor_with(
            watcher,
            invalidations,
            main,
            capture,
        ));
        let first = head(&root)?;
        let started = async {
            loop {
                let current = Arc::clone(&published.read().await.current);
                if current.preparation.is_none() && current.reads.holds_commit(&first) {
                    return;
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(COMMIT_READ_MAX, started).await?;
        std::fs::write(root.join("wide.rs"), "pub fn maple() {}\n")?;
        validation.observe_paths([ProjectPath::new("wide.rs")?])?;
        tokio::time::timeout(COMMIT_READ_MAX, begun.recv())
            .await?
            .ok_or("the first build starts")?;

        // Hold the first build until the next turn has both the commit and the save.
        commit_all(&root, "main moves");
        validation.observe_git_control()?;
        std::fs::write(root.join("lib.rs"), "pub fn birch() {}\n")?;
        validation.observe_paths([ProjectPath::new("lib.rs")?])?;
        let reads = Arc::clone(&published.read().await.current.reads);
        let _awaited = reads.await_commit();
        let second = head(&root)?;
        assert!(reads.owes_commit(&second));

        // A worker joining the parallel parts of the commit can take the save itself.
        // Keep the commit behind a comparison until the save occupies its own worker.
        let comparing = reads.comparing().await;
        release.send(())?;
        tokio::time::timeout(COMMIT_READ_MAX, begun.recv())
            .await?
            .ok_or("the save starts")?;
        drop(comparing);
        let read = tokio::time::timeout(COMMIT_READ_MAX, async {
            while !reads.holds_commit(&second) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        validation.cancellation.cancel();
        release.send(())?;
        supervisor.await?;
        read.map_err(|_| "the commit is read before the save is built")?;
        Ok(())
    }

    /// Work a request waits for goes on while the gate is busy, and other work does not.
    #[tokio::test]
    async fn awaited_work_gives_way_no_longer() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        let gate = main.lanes.gate.clone();
        let cancellation = main.validation.cancellation.clone();
        let turn = gate
            .turn(&main.root, gate.priority(&main.root), &cancellation)
            .await;
        let turn = turn.ok_or("the gate grants a turn")?;

        let is_awaited = Arc::new(AtomicBool::new(false));
        let awaited = Arc::clone(&is_awaited);
        let work = Yielding {
            gate,
            reads: ReadsWait::new(READS_WAIT_MAX),
            cancellation,
            validation: Arc::downgrade(&main.validation),
            found: held(&main).await,
        };
        let work = tokio::spawn(work.run_awaited(
            move || awaited.load(Ordering::SeqCst),
            |gives_way| Ok(gives_way()),
        ));
        tokio::time::sleep(FOLD_PAUSE * 4).await;
        assert!(!work.is_finished(), "it gives way to the turn");
        is_awaited.store(true, Ordering::SeqCst);
        let is_stopped = tokio::time::timeout(std::time::Duration::from_secs(30), work).await???;
        assert!(!is_stopped);
        drop(turn);
        Ok(())
    }

    /// Work that starts beside a running read does its first phase after that read, also when
    /// no build and no read waits.
    #[tokio::test]
    async fn work_beside_a_running_read_goes_on_after_it() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (begun, runs) = tokio::sync::oneshot::channel();
        let (end, held_up) = std::sync::mpsc::channel::<()>();
        let (lane, reads_order) = (main.lanes.read.clone(), Arc::clone(&order));
        let read = tokio::spawn(async move {
            lane.run("contribution comparison", move || {
                let _ = begun.send(());
                let _ = held_up.recv();
                reads_order.lock().expect("order").push("read");
                Ok(())
            })
            .await
        });
        runs.await?;
        let work = Yielding {
            gate: main.lanes.gate.clone(),
            reads: ReadsWait::new(READS_WAIT_MAX),
            cancellation: main.validation.cancellation.clone(),
            validation: Arc::downgrade(&main.validation),
            found: held(&main).await,
        };
        let works_order = Arc::clone(&order);
        let work = tokio::spawn(work.run(move |gives_way| {
            let is_stopped = gives_way();
            works_order.lock().expect("order").push("work");
            Ok(is_stopped)
        }));
        // Longer than a read counts after its wait for a permit.
        tokio::time::sleep(FOLD_PAUSE * 100).await;
        end.send(())?;
        assert!(!tokio::time::timeout(std::time::Duration::from_secs(30), work).await???);
        read.await??;
        assert_eq!(*order.lock().expect("order"), ["read", "work"]);
        Ok(())
    }

    /// Reads that follow each other without an end hold work off for its bound, not longer.
    #[tokio::test]
    async fn a_steady_series_of_reads_does_not_hold_work_off_for_ever() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        let found = held(&main).await;
        let lane = main.lanes.read.clone();
        let series =
            tokio::spawn(async move { while lane.run("a read", || Ok(())).await.is_ok() {} });
        let reads = ReadsWait::new(FOLD_PAUSE * 10);
        let work = Yielding {
            gate: main.lanes.gate.clone(),
            reads: reads.clone(),
            cancellation: main.validation.cancellation.clone(),
            validation: Arc::downgrade(&main.validation),
            found,
        };
        let work = tokio::spawn(work.run(|gives_way| Ok((0..3).any(|_| gives_way()))));
        let is_stopped = tokio::time::timeout(std::time::Duration::from_secs(30), work).await???;
        assert!(!is_stopped);
        assert!(reads.is_spent(), "it gave way to the reads first");
        assert!(!series.is_finished(), "the reads go on");
        series.abort();
        Ok(())
    }

    /// Work on an index ends once its checkout publishes over another one.
    #[tokio::test]
    async fn work_on_an_index_ends_when_the_publication_leaves_it() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        let found = held(&main).await;
        edit(&main, "wide.rs", "pub fn maple() {}\n").await?;
        let work = Yielding {
            gate: main.lanes.gate.clone(),
            reads: ReadsWait::new(READS_WAIT_MAX),
            cancellation: main.validation.cancellation.clone(),
            validation: Arc::downgrade(&main.validation),
            found,
        };
        // Start the work before the fold can take it while joining its parallel tasks.
        let (begun, running) = tokio::sync::oneshot::channel();
        let work = tokio::spawn(work.run(move |gives_way| {
            let _ = begun.send(());
            while !gives_way() {
                std::thread::sleep(FOLD_PAUSE);
            }
            Ok(())
        }));
        tokio::time::timeout(std::time::Duration::from_secs(30), running).await??;
        assert!(!work.is_finished());
        fold(&main).await?;
        rebuilt(&main, build_workspace_candidate).await?;
        tokio::time::timeout(std::time::Duration::from_secs(30), work).await???;
        Ok(())
    }

    /// A panic in the work is answered as an error, and the server goes on.
    #[tokio::test]
    async fn work_that_panics_answers_an_error() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        let work = Yielding {
            gate: main.lanes.gate.clone(),
            reads: ReadsWait::new(READS_WAIT_MAX),
            cancellation: main.validation.cancellation.clone(),
            validation: Arc::downgrade(&main.validation),
            found: held(&main).await,
        };
        let answered = work
            .run(|_| -> Result<(), rift_error::RiftError> { panic!("the build of a fold fails") })
            .await;
        assert!(answered.is_err());
        Ok(())
    }

    /// The fold the main checkout was asked to take is its base before it publishes it, so a
    /// worktree that took it already is not sent back to the one before.
    #[tokio::test]
    async fn the_fold_main_is_asked_to_take_is_the_base_of_the_worktrees() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&main).await;
        edit(&main, "wide.rs", "pub fn maple() {}\n").await?;
        let folded = Arc::new(held(&main).await.folded(&|| false)?);
        main.validation
            .take_base(Arc::clone(&first), Arc::clone(&folded))?;

        let peers = main.peers.clone().ok_or("served beside a worktree")?;
        let base = peers.main_base().await.ok_or("main is prepared")?;
        assert!(Arc::ptr_eq(base.index(), &folded));
        assert!(lies_over(held(&main).await.as_ref(), &first));

        // A base offered while the worktree was compared with another one stays offered.
        let taken = Arc::new(held(&linked).await.folded(&|| false)?);
        linked.validation.set_rebase_target(base);
        linked.validation.take_base(first, taken)?;
        let offered = linked.validation.rebase_target().ok_or("still offered")?;
        assert!(Arc::ptr_eq(offered.index(), &folded));
        Ok(())
    }

    /// A fold does not start while a build holds the gate, and a stopped checkout ends it.
    #[tokio::test]
    async fn a_fold_waits_for_the_running_build_and_ends_with_its_checkout() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked: _linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        edit(&main, "wide.rs", "pub fn maple() {}\n").await?;
        let asked = main.validation.observed_epoch();
        let turn = main.collection_turn().await.ok_or("the gate is free")?;
        let folding = fold(&main);
        tokio::pin!(folding);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut folding)
                .await
                .is_err(),
            "the fold waits"
        );
        main.validation.cancellation.cancel();
        folding.await?;
        assert_eq!(
            main.validation.observed_epoch(),
            asked,
            "nothing was folded"
        );
        drop(turn);
        Ok(())
    }

    /// A fold that waits behind the comparison of another checkout, which waits for the gate,
    /// ends with its own checkout: the other one goes on.
    #[tokio::test]
    async fn a_fold_behind_another_checkout_ends_with_its_own() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        let peers = main.peers.clone().ok_or("served beside a peer")?;
        let turn = main.collection_turn().await.ok_or("the gate is free")?;
        peers.compare_with_offered(&linked.root, &main.lanes.gate);
        // The comparison takes its turn before the fold asks for one, and keeps it: the gate is
        // held.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while peers.folding.try_lock().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let folding = fold(&main);
        tokio::pin!(folding);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut folding)
                .await
                .is_err(),
            "the fold waits"
        );
        main.validation.cancellation.cancel();
        folding.await?;
        assert!(
            peers.folding.try_lock().is_err(),
            "the comparison still waits"
        );
        drop(turn);
        Ok(())
    }

    /// A worktree admitted after the main checkout's `HEAD` moved and before its new
    /// publication takes the old one as its base, and rebases once the new one is there.
    #[tokio::test]
    async fn a_worktree_admitted_between_the_head_move_and_its_publication_rebases() -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&main).await?;
        let first = held(&main).await;
        std::fs::write(main.root.join("wide.rs"), "pub fn maple() {}\n")?;
        commit_all(&main.root, "main moves");
        prepare_initial_workspace(&linked).await?;
        assert!(lies_over(held(&linked).await.as_ref(), &first));
        let asked = linked.validation.observed_epoch();

        main.validation.observe_whole_workspace()?;
        assert_eq!(
            rebuilt(&main, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        let complete = offered_base(&main, &linked, asked).await?;
        assert_eq!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        assert!(lies_over(held(&linked).await.as_ref(), &complete));
        Ok(())
    }

    /// A worktree prepared before the main checkout holds every file until that one is ready.
    /// It is then asked to lie over its index, and an edit after it reads one file.
    #[tokio::test]
    async fn a_worktree_prepared_before_the_main_checkout_takes_its_base_once_that_is_ready()
    -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&linked).await?;
        assert!(held(&linked).await.base().is_none());
        let asked = linked.validation.observed_epoch();
        prepare_initial_workspace(&main).await?;
        let complete = offered_base(&main, &linked, asked).await?;
        assert_eq!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Unchanged
        );
        let before = held(&linked).await;
        assert!(lies_over(&before, &complete));
        assert_eq!(before.own_file_count(), 1, "lib.rs differs");
        assert!(!before.symbols("cedar")?.is_empty());

        let edited = ProjectPath::new("wide.rs")?;
        std::fs::write(
            linked.root.join(edited.as_str()),
            "pub fn wide() {}\npub fn maple() {}\n",
        )?;
        linked.validation.observe_paths([edited])?;
        assert_eq!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        let after = held(&linked).await;
        assert!(lies_over(&after, &held(&main).await));
        assert_eq!(
            after.sources_shared_with(&before),
            before.file_count() - 1,
            "one file is parsed"
        );
        Ok(())
    }

    /// The edits of a worktree prepared before the main checkout lie over its own whole
    /// index. An edit that comes once the main checkout is ready, before the worktree took
    /// its index as the base, is laid over that index with the earlier ones.
    #[tokio::test]
    async fn an_edited_worktree_that_held_every_file_takes_the_base_with_its_next_edit()
    -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        prepare_initial_workspace(&linked).await?;
        let first = held(&linked).await;
        edit(&linked, "wide.rs", "pub fn maple() {}\n").await?;
        assert!(lies_over(held(&linked).await.as_ref(), &first));

        let asked = linked.validation.observed_epoch();
        prepare_initial_workspace(&main).await?;
        let complete = offered_base(&main, &linked, asked).await?;
        edit(&linked, "extra0.rs", "pub fn birch() {}\n").await?;
        let index = held(&linked).await;
        assert!(lies_over(&index, &complete));
        assert_eq!(
            index.own_file_count(),
            3,
            "lib.rs and the edited files differ"
        );
        assert!(!index.symbols("maple")?.is_empty());
        assert!(!index.symbols("birch")?.is_empty());
        Ok(())
    }

    /// A worktree that shares less than half of its tree with the main checkout stays whole.
    /// The comparison that found so drops the base, so no later capture builds over it.
    #[tokio::test]
    async fn a_worktree_that_shares_little_with_the_main_checkout_drops_the_offered_base()
    -> TestResult {
        let Checkouts {
            _folders,
            _invalidations,
            main,
            linked,
        } = Checkouts::served()?;
        for number in 0..18 {
            std::fs::write(
                linked.root.join(format!("extra{number}.rs")),
                format!("pub fn moved{number}() {{}}\n"),
            )?;
        }
        prepare_initial_workspace(&linked).await?;
        let asked = linked.validation.observed_epoch();
        prepare_initial_workspace(&main).await?;
        drops_the_offered_base(&linked, asked).await?;

        linked.validation.observe_whole_workspace()?;
        assert_ne!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Superseded
        );
        assert!(held(&linked).await.base().is_none());
        let current = Arc::clone(&linked.published.read().await.current);
        assert!(linked.validation.whole_index_target(&current).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_pinned_base_has_its_reads_built_once_for_every_worktree() {
        let directory = tempfile::tempdir().expect("checkout");
        std::fs::write(directory.path().join("lib.rs"), "pub fn held() {}\n").expect("source");
        let root = directory.path().to_path_buf();
        let index = Arc::new(
            tokio::task::spawn_blocking(move || {
                rift_index::WorkspaceIndex::build(
                    &root,
                    rift_index::WorkspaceIndexLimits::default(),
                    &rift_core::SourceVisibility::default(),
                    &rift_core::TextFileInclusion::default(),
                )
            })
            .await
            .expect("build task")
            .expect("indexed checkout"),
        );
        assert!(!index.reads_prepared(), "a build leaves its reads lazy");
        prepare_pinned_reads(&index).await;
        assert!(index.reads_prepared());
        // A second pin finds them built and builds nothing.
        prepare_pinned_reads(&index).await;
        assert!(index.reads_prepared());
    }
}
