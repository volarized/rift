//! The indexes the checkouts of one repository share inside one serving process.
//!
//! A linked worktree holds almost every file its repository's main checkout holds. The
//! main checkout derives its whole index. A linked worktree lays its index over the
//! complete index the main checkout publishes, its base, and reads, parses, and analyzes
//! only the files that differ from it. A linked worktree admitted before the main
//! checkout published derives its whole index, and no worktree is the base of another.
//!
//! A linked worktree holds its base as the publication of one moment. When the main
//! checkout publishes a whole capture that started after its `HEAD` moved, each linked
//! worktree that lies over a base rebases onto that publication, and drops the old base once
//! its own index replaced it. A worktree whose index was derived under other inputs, such as
//! another language selection in its own `rift.toml`, keeps the base it holds. The main
//! checkout's uncommitted edits publish its own index and rebase no worktree.
//!
//! A worktree whose index holds every file, because it was prepared before the main checkout
//! or shared less than half of its tree with it, is not asked to rebase. Its next whole
//! capture is laid over the publication last offered to it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::{OwnedMutexGuard, RwLock};
use tokio_util::sync::CancellationToken;

use crate::validation::{IndexState, IndexValidation};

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
}

/// The commits the main checkout's `HEAD` named as two of its captures started.
///
/// Git moves `HEAD` once it wrote the files, so a whole capture that started at a commit
/// holds all of its files. One that started before the move can hold a part of them,
/// whatever `HEAD` names by the time it publishes.
#[derive(Debug, Default)]
struct MainHeads {
    /// The last whole capture the main checkout published.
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
        }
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

    /// Worktrees whose complete index this serving process holds now.
    pub(crate) async fn indexed_roots(&self) -> std::collections::BTreeSet<PathBuf> {
        let mut indexed = std::collections::BTreeSet::new();
        for (root, served) in self.served() {
            let Some(state) = served.state.upgrade() else {
                continue;
            };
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
        // Before the base is read: a publication that lands in between then finds another
        // commit recorded, and is offered to this worktree too.
        self.record_base_taken();
        let base = self.main_base().await?;
        Some((base, self.authority_root.to_path_buf()))
    }

    /// The complete index the main checkout publishes now, pinned at its stored generation,
    /// when it publishes one that holds every file.
    async fn main_base(&self) -> Option<rift_index::WorkspaceBase> {
        let state = self.main_checkout()?;
        let current = Arc::clone(&state.read().await.current);
        if current.preparation.is_some() {
            return None;
        }
        let index = current.reads.workspace_index_handle();
        if index.base().is_some() {
            return None;
        }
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

    /// The commit `HEAD` names as a capture of the checkout at `root` starts, when that is
    /// the main checkout; its publication hands it to [`Self::main_published`].
    pub(crate) async fn head_at_capture(&self, root: &Path) -> Option<String> {
        if root != &*self.authority_root {
            return None;
        }
        main_head(root).await
    }

    /// Called as the initial preparation of the checkout at `root` starts, before it reads
    /// a file. The index the main checkout then publishes is the first one a worktree can
    /// take as its base.
    pub(crate) async fn preparation_started(&self, root: &Path) {
        if let Some(head) = self.head_at_capture(root).await {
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

    /// Called after the checkout at `root` published a whole capture that started at the
    /// commit `head`. When it is the main checkout and the worktrees hold a base captured at
    /// another commit, every linked worktree that lies over a base takes this publication as
    /// its base: it rebases when its supervisor runs, and lets go of the base it held.
    ///
    /// A publication captured at the same commit, such as one that holds the main
    /// checkout's uncommitted edits, rebases no worktree.
    pub(crate) async fn main_published(&self, root: &Path, head: String) {
        if root != &*self.authority_root {
            return;
        }
        self.locked_heads().published = Some(head.clone());
        if !self.bases_differ_from(&head) {
            return;
        }
        let Some(base) = self.main_base().await else {
            return;
        };
        self.locked_heads().based = Some(head);
        for (root, served) in self.served() {
            if root == *self.authority_root {
                continue;
            }
            let Some(validation) = served.validation.upgrade() else {
                continue;
            };
            validation.set_rebase_target(base.clone());
            if let Err(error) = validation.rebase_if_behind() {
                rift_tracing::warn!(
                    component = "index",
                    operation = "index.build",
                    root = %root.display(),
                    error = %error,
                    "a worktree could not be asked to rebase onto the main checkout"
                );
            }
        }
    }

    /// Called after the initial preparation of the checkout at `root` published its complete
    /// index. When it is the main checkout, each linked worktree prepared before it holds
    /// every file itself: the next whole capture of that worktree is laid over this index.
    pub(crate) async fn main_prepared(&self, root: &Path) {
        if root != &*self.authority_root {
            return;
        }
        let linked = self
            .served()
            .into_iter()
            .filter(|(root, _)| *root != *self.authority_root)
            .filter_map(|(_, served)| served.validation.upgrade())
            .collect::<Vec<_>>();
        if linked.is_empty() {
            return;
        }
        self.record_base_taken();
        let Some(base) = self.main_base().await else {
            return;
        };
        for validation in linked {
            validation.set_rebase_target(base.clone());
        }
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

    /// The index state the main checkout publishes, while it is served.
    fn main_checkout(&self) -> Option<Arc<RwLock<IndexState>>> {
        let checkouts = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        checkouts.get(&*self.authority_root)?.state.upgrade()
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
async fn main_head(root: &Path) -> Option<String> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        rift_history::Repository::open(&root)
            .ok()?
            .resolve("HEAD")
            .ok()
            .map(|head| head.commit_id())
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use rift_core::ProjectPath;
    use rift_history::fixture::{commit_all, commit_settled, git, init};
    use rift_index::{ChangeSet, WorkspaceIndex};
    use tokio::sync::mpsc;

    use super::*;
    use crate::blocking::WorkerLanes;
    use crate::validation::tests::preparation_context;
    use crate::validation::{
        CaptureWorkspace, IndexSupervisorContext, RebuildOutcome, RebuildRequest,
        WorkspaceCandidate, build_workspace_candidate, prepare_initial_workspace,
        rebuild_workspace,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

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
            let lanes = WorkerLanes::isolated(2, 60_000);
            let (main, main_invalidations) = served_context(&peers, &main, &lanes)?;
            let (linked, linked_invalidations) = served_context(&peers, &linked, &lanes)?;
            Ok(Self {
                _folders: [folder, parent],
                _invalidations: [main_invalidations, linked_invalidations],
                main,
                linked,
            })
        }
    }

    /// The context of the checkout at `root` in the server that runs on `lanes`.
    fn served_context(
        peers: &PeerIndexes,
        root: &Path,
        lanes: &WorkerLanes,
    ) -> TestResult<(IndexSupervisorContext, mpsc::Receiver<()>)> {
        let (mut context, invalidations) =
            preparation_context(root, IndexValidation::new, lanes.clone())?;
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
        assert!(
            linked.validation.observed_epoch() > asked,
            "the new HEAD asks the worktree to rebase"
        );
        assert_ne!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Superseded
        );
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
        let covered = Arc::new(Mutex::new(None));
        let recorded = Arc::clone(&covered);
        let capture = move |root: &Path, limits, request: &RebuildRequest| {
            let candidate = build_workspace_candidate(root, limits, request)?;
            if let WorkspaceCandidate::Stable { change_set, .. } = &candidate {
                *recorded.lock().unwrap_or_else(PoisonError::into_inner) = Some(change_set.clone());
            }
            Ok(candidate)
        };
        assert_eq!(rebuilt(&linked, capture).await?, RebuildOutcome::Published);
        let covered = covered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(ChangeSet::Incremental(changes)) = &covered else {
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

    /// Git moves the main checkout's `HEAD` while a capture that holds a part of the
    /// commit's files runs. Its publication is no base for the worktree; the one captured
    /// at the new `HEAD` is.
    #[tokio::test]
    async fn a_publication_captured_before_the_head_move_is_replaced_by_the_complete_one()
    -> TestResult {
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
        let capture = |root: &Path, limits, request: &RebuildRequest| {
            let candidate = build_workspace_candidate(root, limits, request)?;
            std::fs::write(root.join("fresh.rs"), "pub fn fresh() {}\n")
                .expect("the commit's last file is written after the capture");
            commit_all(root, "main moves");
            Ok(candidate)
        };
        assert_eq!(rebuilt(&main, capture).await?, RebuildOutcome::Published);
        let partial = held(&main).await;
        assert!(!partial.symbols("maple")?.is_empty());
        assert!(partial.symbols("fresh")?.is_empty());
        assert_eq!(
            linked.validation.observed_epoch(),
            asked,
            "a capture that started before the HEAD move is no new base"
        );

        main.validation.observe_whole_workspace()?;
        assert_rebases_onto_the_complete_publication(&main, &linked).await
    }

    /// The events of a commit arrive one by one, so a capture that starts at the new `HEAD`
    /// can name a part of its files. Its publication is no base for the worktree; the whole
    /// capture it asks for is.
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

    /// Runs the whole capture the main checkout owes at its new `HEAD`, then the rebuild the
    /// linked worktree owes after it: the worktree lies over the publication that holds
    /// `fresh.rs`.
    async fn assert_rebases_onto_the_complete_publication(
        main: &IndexSupervisorContext,
        linked: &IndexSupervisorContext,
    ) -> TestResult {
        let asked = linked.validation.observed_epoch();
        assert_eq!(
            rebuilt(main, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        let complete = held(main).await;
        assert!(!complete.symbols("fresh")?.is_empty());
        assert!(
            linked.validation.observed_epoch() > asked,
            "the whole capture at the new HEAD asks the worktree to rebase"
        );
        assert_eq!(
            rebuilt(linked, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        assert!(lies_over(held(linked).await.as_ref(), &complete));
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
        assert!(
            linked.validation.observed_epoch() > asked,
            "the publication of the new HEAD asks the worktree to rebase"
        );
        assert_eq!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        assert!(lies_over(held(&linked).await.as_ref(), &held(&main).await));
        Ok(())
    }

    /// A worktree prepared before the main checkout holds every file. Its next whole capture
    /// lies over the main checkout's index, and an edit after it reads one file.
    #[tokio::test]
    async fn a_worktree_prepared_before_the_main_checkout_takes_its_base_at_a_whole_capture()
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
        assert_eq!(
            linked.validation.observed_epoch(),
            asked,
            "a worktree that holds every file is not asked to capture"
        );

        linked.validation.observe_whole_workspace()?;
        assert_eq!(
            rebuilt(&linked, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        let before = held(&linked).await;
        assert!(lies_over(&before, &held(&main).await));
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

    /// A worktree that shares less than half of its tree with the main checkout stays whole.
    /// The capture that found so drops the base, so no later capture builds over it again.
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
        prepare_initial_workspace(&main).await?;
        let current = Arc::clone(&linked.published.read().await.current);
        assert!(linked.validation.whole_index_target(&current).is_some());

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
