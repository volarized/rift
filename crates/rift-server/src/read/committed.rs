//! The commits a checkout stands on, read from the index in memory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_error::errors;
use rift_history::{GitSourceSelection, GitSourceState, Repository, TreeFile};
use rift_index::{EarlierTree, RiftError, WorkspaceIndex, WorkspaceIndexLimits};
use rift_protocol::change::ChangeSelection;
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::dependencies::DependenciesConfiguration;
use rift_protocol::read::RevisionId;
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

use super::{ReadService, SourceStateSelection, SourceStateSelectors, base_of};

/// How long a preparation sleeps before it looks again whether a comparison reads.
const COMPARISON_PAUSE: std::time::Duration = std::time::Duration::from_millis(5);

/// What decides which files of a commit an index of it holds, and how it reads them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommitRules {
    pub(crate) limits: WorkspaceIndexLimits,
    pub(crate) visibility: SourceVisibility,
    pub(crate) inclusion: TextFileInclusion,
    pub(crate) languages: LanguageFileSelections,
}

/// The rules the next comparison of a checkout is expected to read a commit under.
#[derive(Debug, Default)]
struct ExpectedRules {
    /// The ones of the checkout itself, recorded before a comparison read a commit there.
    own: Option<CommitRules>,
    /// The ones the last comparison read a commit under, until those of the checkout change.
    compared: Option<CommitRules>,
}

impl ExpectedRules {
    /// The rules in force, none while no comparison is expected.
    fn in_force(&self) -> Option<&CommitRules> {
        self.compared.as_ref().or(self.own.as_ref())
    }

    /// Records `rules` as the ones of the checkout itself.
    fn follow_checkout(&mut self, rules: CommitRules) {
        let earlier = self.own.replace(rules);
        if earlier.is_some() && earlier != self.own {
            self.compared = None;
        }
    }
}

/// The commits a checkout and its main checkout stand on, each held over the one whole index
/// the publications of the checkout lie over. The publications of one base share them, and
/// they go with the base.
#[derive(Debug, Default)]
pub(super) struct CommitTrees {
    held: Mutex<Vec<CommitTree>>,
    /// The rules the next comparison is expected to read a commit under. The bases of a
    /// checkout share them.
    expected: Arc<Mutex<ExpectedRules>>,
    /// The commit whose preparation failed last, and the rules it was read under.
    failed: Mutex<Option<(String, CommitRules)>>,
    /// Held for reading by each comparison, and for writing while a commit is prepared.
    comparisons: Arc<RwLock<()>>,
    /// The comparisons that wait for a commit, or for a publication they compare it with.
    awaiting: AtomicUsize,
    /// Set while a preparation waits for the comparisons or builds.
    is_preparing: Arc<AtomicBool>,
}

/// The one preparation of a commit under way over a base, until it drops.
#[derive(Debug)]
pub struct CommitPreparation {
    is_preparing: Arc<AtomicBool>,
}

impl Drop for CommitPreparation {
    fn drop(&mut self) {
        self.is_preparing.store(false, Ordering::SeqCst);
    }
}

/// One comparison, from before it reads until it answered: no commit is prepared beside it.
#[derive(Debug)]
pub struct ComparisonInProgress {
    _comparisons: OwnedRwLockReadGuard<()>,
}

/// One comparison counted among those that wait for a commit, until it drops.
#[derive(Debug)]
pub struct AwaitedCommit(Arc<CommitTrees>);

impl Drop for AwaitedCommit {
    fn drop(&mut self) {
        self.0.awaiting.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug)]
struct CommitTree {
    commit: String,
    rules: CommitRules,
    /// What the policy of `rules` keeps of the commit.
    files: Arc<[TreeFile]>,
    /// `None` when the base was derived under other rules, or its checkout is gone.
    index: Option<Arc<WorkspaceIndex>>,
    /// While only declarations are needed, keep one replay source over
    /// this base. No chain of earlier commits is retained.
    earlier: Option<Arc<rift_analysis::WorkspaceSemantics>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommitUse {
    Prepare,
    Read,
    Graph,
}

impl CommitTree {
    fn limited(&self) -> bool {
        self.index
            .as_ref()
            .is_some_and(|index| index.has_limited_lookups())
    }
}

impl CommitTrees {
    /// The trees a publication of `next` holds after one of `previous` that held these.
    pub(super) fn after(
        self: &Arc<Self>,
        previous: &WorkspaceIndex,
        next: &WorkspaceIndex,
    ) -> Arc<Self> {
        if std::ptr::eq(whole(previous), whole(next)) {
            Arc::clone(self)
        } else {
            Arc::new(Self {
                expected: Arc::clone(&self.expected),
                ..Self::default()
            })
        }
    }

    fn locked(&self) -> MutexGuard<'_, Vec<CommitTree>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn locked_expected(&self) -> MutexGuard<'_, ExpectedRules> {
        self.expected.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The rules the next comparison is expected to read a commit under.
    fn expected_rules(&self) -> Option<CommitRules> {
        self.locked_expected().in_force().cloned()
    }

    fn locked_failed(&self) -> MutexGuard<'_, Option<(String, CommitRules)>> {
        self.failed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the preparation of `commit` failed under the rules in force.
    fn failed_on(&self, commit: &str) -> bool {
        let expected = self.expected_rules();
        self.locked_failed()
            .as_ref()
            .is_some_and(|(failed, rules)| failed == commit && Some(rules) == expected.as_ref())
    }

    /// The tree of `commit` under `rules`, once a read built it.
    fn find(&self, commit: &str, rules: &CommitRules, purpose: CommitUse) -> Option<CommitTree> {
        let mut trees = self.locked();
        let at = trees
            .iter()
            .position(|tree| tree.commit == commit && tree.rules == *rules)?;
        // A preparation can finish before the reader takes the comparison lock.
        // Hand it over once even when some answers did not fit.
        if purpose != CommitUse::Prepare && trees[at].limited() {
            return Some(trees.swap_remove(at));
        }
        Some(trees[at].clone())
    }

    /// The commits read so far under `rules`, the ones no checkout stands on any more
    /// included: they stay until the next commit is held.
    fn under(&self, rules: &CommitRules) -> Vec<CommitTree> {
        let trees = self.locked();
        let trees = trees.iter().filter(|tree| tree.rules == *rules);
        trees.cloned().collect()
    }

    /// Holds `built` beside the trees of the other `commits` under the same rules, and
    /// answers the index of its commit: the one held already, when another read was faster.
    fn keep(
        &self,
        built: CommitTree,
        commits: &[String],
        purpose: CommitUse,
    ) -> Option<Arc<WorkspaceIndex>> {
        let mut trees = self.locked();
        trees.retain(|tree| commits.contains(&tree.commit) && tree.rules == built.rules);
        if let Some(at) = trees.iter().position(|tree| tree.commit == built.commit) {
            if !trees[at].limited() && (trees[at].earlier.is_none() || built.earlier.is_some()) {
                return trees[at].index.clone();
            }
            // A concurrent complete build takes precedence.
            trees.swap_remove(at);
        }
        if purpose != CommitUse::Prepare && built.limited() {
            return built.index;
        }
        let index = built.index.clone();
        trees.push(built);
        index
    }
}

/// The index that holds every file `index` reads: its base, or itself.
fn whole(index: &WorkspaceIndex) -> &WorkspaceIndex {
    index.base().map_or(index, |base| base.index())
}

/// The path of the workspace of `repository` below its checkout.
fn below(repository: &Repository) -> Option<PathBuf> {
    let root = repository.root().strip_prefix(repository.worktree_root());
    root.map(Path::to_path_buf).ok()
}

impl ReadService {
    /// The commits this checkout and its main checkout stand on, when `repository` is this
    /// workspace in one of the checkouts of its repository; none otherwise.
    fn checked_out_commits(&self, repository: &Repository) -> Result<Vec<String>, RiftError> {
        if self.revision.is_some() || self.source_policy.is_none() {
            return Ok(Vec::new());
        }
        let served = Repository::open(self.index.root())?;
        let folder = below(&served);
        if folder.is_none()
            || folder != below(repository)
            || served.common_directory() != repository.common_directory()
        {
            return Ok(Vec::new());
        }
        let main = served
            .main_worktree_root()
            .and_then(|root| Repository::open(&root).ok());
        Ok(std::iter::once(&served)
            .chain(&main)
            .filter_map(|checkout| checkout.resolve("HEAD").ok())
            .map(|head| head.commit_id())
            .collect())
    }

    /// Whether this checkout or its main checkout stands on `commit` of `repository`, so that
    /// the index in memory holds most of its files.
    pub(crate) fn stands_on(
        &self,
        repository: &Repository,
        commit: &str,
    ) -> Result<bool, RiftError> {
        let commits = self.checked_out_commits(repository)?;
        Ok(commits.iter().any(|held| held == commit))
    }

    /// The index of `commit`, which `selected` reads, over the index in memory: only the files
    /// that differ from there are read, and all publications of one base share the result.
    /// `files` lists what the policy of `rules` keeps of the commit.
    ///
    /// `None` for a commit neither this checkout nor its main checkout stands on, for one read
    /// under other rules than the index in memory was, and when the checkout of that index is
    /// gone.
    pub(crate) fn commit_index_until(
        &self,
        (selected, commit): (&GitSourceSelection, &str),
        rules: &CommitRules,
        files: &dyn Fn() -> Result<Vec<TreeFile>, RiftError>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Arc<WorkspaceIndex>>, RiftError> {
        self.commit_index_for((selected, commit), rules, files, cancelled, CommitUse::Read)
    }

    fn commit_index_for(
        &self,
        (selected, commit): (&GitSourceSelection, &str),
        rules: &CommitRules,
        files: &dyn Fn() -> Result<Vec<TreeFile>, RiftError>,
        cancelled: &(dyn Fn() -> bool + Sync),
        purpose: CommitUse,
    ) -> Result<Option<Arc<WorkspaceIndex>>, RiftError> {
        let commits = self.checked_out_commits(selected.repository())?;
        if !commits.iter().any(|held| held == commit) {
            return Ok(None);
        }
        if let Some(mut tree) = self.commit_trees.find(commit, rules, purpose) {
            if purpose == CommitUse::Graph
                && let (Some(index), Some(earlier)) = (&tree.index, tree.earlier.take())
            {
                tree.index = Some(Arc::new(index.resolve_commit(&earlier, cancelled)?));
                return Ok(self.commit_trees.keep(tree, &commits, purpose));
            }
            return Ok(tree.index);
        }
        // Built without the lock. A thread that waits for a part of the build takes on other
        // reads meanwhile, and one of them can ask for this commit: it would wait for the
        // thread it runs on. Reads that ask at once each build the tree and share one.
        let files = files()?;
        let held = self.commit_trees.under(rules);
        // The first preparation supplies a replay source. After HEAD
        // moves, a comparison needs only the new declarations.
        let replay = held.iter().find_map(|tree| {
            let graph = tree.index.as_ref()?.resolved_edges();
            graph.or(tree.earlier.as_ref())
        });
        let read_before = held.iter().filter_map(|tree| {
            Some(EarlierTree {
                index: tree.index.as_deref()?,
                committed: Some(&tree.files),
            })
        });
        let checkout = EarlierTree {
            index: &self.index,
            committed: None,
        };
        let earlier = read_before.chain([checkout]).collect::<Vec<_>>();
        let index = WorkspaceIndex::of_commit_over(
            (self.index.root(), &base_of(&self.index)),
            &earlier,
            selected,
            (&files, purpose != CommitUse::Graph && replay.is_some()),
            rules.limits,
            (&rules.inclusion, &rules.languages),
            cancelled,
        )?
        .map(Arc::new);
        let pending = index
            .as_ref()
            .is_some_and(|tree| tree.resolved_edges().is_none());
        let built = CommitTree {
            commit: commit.to_owned(),
            rules: rules.clone(),
            files: files.into(),
            earlier: replay.filter(|_| pending).cloned(),
            index,
        };
        Ok(self.commit_trees.keep(built, &commits, purpose))
    }

    /// The index of the commit `revision` names, as [`Self::commit_index_until`] answers it, with
    /// the id of that commit.
    fn named_commit_index(
        &self,
        revision: &RevisionId,
        rules: &CommitRules,
        cancelled: &(dyn Fn() -> bool + Sync),
        purpose: CommitUse,
    ) -> Result<Option<(String, Arc<WorkspaceIndex>)>, RiftError> {
        let root = self.index.root();
        let repository = Repository::open(root)?;
        let resolved = super::resolved_commit(&repository, revision)?;
        let commit = resolved.commit_id();
        let selected = repository.select_source(GitSourceState::Commit(resolved), None)?;
        let visible = rift_index::RevisionPaths::build(root, &rules.visibility)?;
        let files = || selected.files(&|path| visible.includes(path));
        let index =
            self.commit_index_for((&selected, &commit), rules, &files, cancelled, purpose)?;
        Ok(index.map(|index| (commit, index)))
    }

    /// Records that comparisons read the commits of this checkout under `rules`, so the next
    /// one is worth preparing; see [`Self::prepare_commit`].
    pub(crate) fn expect_comparisons(&self, rules: CommitRules) {
        self.commit_trees.locked_expected().compared = Some(rules);
    }

    /// Counts one comparison among those that wait for a commit, before it waits for the
    /// publication of a save: a preparation then reads the commit beside that build.
    #[must_use]
    pub fn await_commit(&self) -> AwaitedCommit {
        self.commit_trees.awaiting.fetch_add(1, Ordering::SeqCst);
        AwaitedCommit(Arc::clone(&self.commit_trees))
    }

    /// Records that a comparison is worth preparing for before the first one: one of this
    /// checkout with its commit, under the rules its files are read under. The rules the last
    /// comparison read under stay in force until those of the checkout change.
    pub fn expect_first_comparison(
        &self,
        visibility: SourceVisibility,
        inclusion: TextFileInclusion,
        languages: LanguageFileSelections,
    ) {
        let rules = CommitRules {
            limits: self.index.limits(),
            visibility,
            inclusion,
            languages,
        };
        self.commit_trees.locked_expected().follow_checkout(rules);
    }

    /// The commit this checkout stands on, when a side of `change` names it: the one commit
    /// that is prepared, so the one a comparison waits for. A name that resolves to nothing is
    /// left to the comparison, which refuses it.
    #[must_use]
    pub fn compared_head(&self, change: &ChangeSelection) -> Option<String> {
        let sides = [&change.from, &change.to];
        let named = sides
            .iter()
            .filter(|side| side.submodule.is_none())
            .filter_map(|side| Some((side.worktree.as_deref(), side.revision.clone()?)))
            .collect::<Vec<_>>();
        if named.is_empty() {
            return None;
        }
        let served = Repository::open(self.index.root()).ok()?;
        let head = served.resolve("HEAD").ok()?.commit_id();
        let names_head = named.into_iter().any(|(worktree, revision)| {
            let elsewhere = worktree.and_then(|root| Repository::open(Path::new(root)).ok());
            let repository = elsewhere.as_ref().unwrap_or(&served);
            super::resolved_commit(repository, &RevisionId(revision))
                .is_ok_and(|commit| commit.commit_id() == head)
        });
        names_head.then_some(head)
    }

    /// Starts one comparison: waits until a commit under preparation is held, and keeps
    /// another preparation from starting until the answer drops.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future ends the wait; it changes no state.
    pub async fn comparing(&self) -> ComparisonInProgress {
        let _awaiting = self.await_commit();
        let comparisons = Arc::clone(&self.commit_trees.comparisons);
        ComparisonInProgress {
            _comparisons: comparisons.read_owned().await,
        }
    }

    /// Whether a comparison waits for [`Self::prepare_commit`]; see [`Self::await_commit`].
    #[must_use]
    pub fn is_comparison_waiting(&self) -> bool {
        self.commit_trees.awaiting.load(Ordering::SeqCst) > 0
    }

    /// Whether [`Self::prepare_commit`] has `commit`, the one the checkout stands on, to
    /// build: a comparison read a commit before or is expected, and this one is not held.
    #[must_use]
    pub fn owes_commit(&self, commit: &str) -> bool {
        self.commit_trees.expected_rules().is_some_and(|rules| {
            self.commit_trees
                .find(commit, &rules, CommitUse::Prepare)
                .is_none()
        })
    }

    /// Whether `commit` is prepared for the next comparison.
    #[must_use]
    pub fn holds_commit(&self, commit: &str) -> bool {
        let expected = self.commit_trees.expected_rules();
        expected.is_some_and(|rules| {
            self.commit_trees
                .find(commit, &rules, CommitUse::Prepare)
                .is_some()
        })
    }

    /// Records that the preparation of `commit` failed: over this base it begins again only
    /// for a comparison that waits for it.
    pub fn note_failed_preparation(&self, commit: &str) {
        let rules = self.commit_trees.expected_rules();
        *self.commit_trees.locked_failed() = rules.map(|rules| (commit.to_owned(), rules));
    }

    /// Takes on the preparation of `commit`, or answers none when it is not owed, when it
    /// failed before and no comparison waits, or when another preparation is under way:
    /// whoever holds that one asks again when it ends.
    #[must_use]
    pub fn begin_preparation(&self, commit: &str) -> Option<CommitPreparation> {
        let is_preparing = &self.commit_trees.is_preparing;
        let is_futile = self.commit_trees.failed_on(commit) && !self.is_comparison_waiting();
        if !self.owes_commit(commit) || is_futile || is_preparing.swap(true, Ordering::SeqCst) {
            return None;
        }
        Some(CommitPreparation {
            is_preparing: Arc::clone(is_preparing),
        })
    }

    /// Reads the commit the checkout stands on over the index in memory, as the next
    /// comparison would, and holds it for that one. Does nothing while none is expected.
    /// Waits until no comparison reads, for one builds what it needs itself. `cancelled` is
    /// asked while it waits and between the phases of the build. Not for a thread that runs
    /// async tasks.
    ///
    /// # Errors
    ///
    /// Returns an error for an unavailable repository, a commit that cannot be indexed within
    /// bounds, and a cancelled build.
    pub fn prepare_commit(&self, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), RiftError> {
        while !self.try_prepare_commit(cancelled)? {
            if cancelled() {
                return errors::server::read_cancelled().fail();
            }
            std::thread::sleep(COMPARISON_PAUSE);
        }
        Ok(())
    }

    /// Prepare the commit as in [`Self::prepare_commit`], or answer false if a
    /// comparison is using it. A worker must stay free to run that comparison.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::prepare_commit`].
    #[rift_tracing::timed("index.prepare_commit", component = "index")]
    pub fn try_prepare_commit(
        &self,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<bool, RiftError> {
        let Ok(_comparisons) = self.commit_trees.comparisons.try_write() else {
            return Ok(false);
        };
        // Before the first phase as well: the build of a save can have begun meanwhile.
        if cancelled() {
            return errors::server::read_cancelled().fail();
        }
        // The comparison that just ended can have read the commit under other rules.
        let Some(rules) = self.commit_trees.expected_rules() else {
            return Ok(true);
        };
        let head = RevisionId("HEAD".to_owned());
        if let Some((commit, index)) =
            self.named_commit_index(&head, &rules, cancelled, CommitUse::Prepare)?
            && index.has_limited_lookups()
        {
            // Avoid repeating a background preparation until a reader needs it.
            self.note_failed_preparation(&commit);
            return Ok(true);
        }
        // A comparison that began to wait meanwhile can name a commit made meanwhile. The same
        // one is found held.
        if self.is_comparison_waiting() {
            self.named_commit_index(&head, &rules, cancelled, CommitUse::Prepare)?;
        }
        Ok(true)
    }

    /// How many commits this snapshot reads from the index in memory.
    #[cfg(test)]
    pub(crate) fn commits_in_memory(&self) -> usize {
        let trees = self.commit_trees.locked();
        trees.iter().filter(|tree| tree.index.is_some()).count()
    }

    /// The snapshot of the commit `selection` names, for reads of symbols, edges and flows,
    /// out of the index in memory. `None` where [`Self::at_source_state`] has to build it: for
    /// another Git state than a commit this checkout or its main checkout stands on, and
    /// under other rules than this snapshot was built with.
    ///
    /// # Errors
    /// Returns an error for an unavailable repository, an invalid revision, or a commit that
    /// cannot be indexed within bounds.
    pub fn at_commit_in_memory(
        &self,
        selection: &SourceStateSelection,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
        history: HistoryConfiguration,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Self>, RiftError> {
        let Some(revision) = selection
            .revision
            .as_ref()
            .filter(|_| !selection.cached && selection.submodule.is_none())
        else {
            return Ok(None);
        };
        let rules = CommitRules {
            limits,
            visibility: visibility.clone(),
            inclusion: text_inclusion.clone(),
            languages: languages.clone(),
        };
        let held = self.named_commit_index(revision, &rules, cancelled, CommitUse::Graph)?;
        Ok(held.map(|(commit, index)| Self {
            tree_revision: index.tree_revision(),
            index,
            source_state: SourceStateSelectors::default(),
            revision: Some(RevisionId(commit)),
            history,
            source_policy: None,
            context: Arc::default(),
            awaited_context: None,
            dependency_configuration: DependenciesConfiguration::default(),
            stored_history: std::sync::OnceLock::new(),
            captured_edges: super::HeldEdges::default(),
            blank_names: Arc::default(),
            commit_trees: Arc::default(),
        }))
    }
}
