//! Which worktrees the server indexes in the background: the main worktree and the newest
//! others, up to the `[server] workspaces` limit, and what each one's stored state says
//! about its build. It also stores the index a request built for a worktree.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use rift_error::{RiftError, errors};
use rift_history::{Repository, WorkingTreeRows};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::index_management::{
    WorktreeEntry, WorktreeState, set_worktree_state, unix_millis, worktree_states,
};
use crate::server::RiftMcp;

/// Orders the state of a served index and the state of a worktree that leaves the index: a
/// stopped workspace stores nothing after its leaving is stored.
static SERVED: Mutex<()> = Mutex::new(());

/// One worktree selected for background indexing.
#[derive(Clone, Debug)]
pub(crate) struct Wanted {
    entry: WorktreeEntry,
    head: Option<String>,
    /// The files that differed from `HEAD` when the build was planned; see [`Self::measured`].
    tree: Option<WorkingTreeRows>,
}

impl Wanted {
    pub(crate) fn root(&self) -> &Path {
        &self.entry.root
    }

    pub(crate) const fn activity(&self) -> u64 {
        self.entry.activity
    }

    pub(crate) const fn state(&self) -> &WorktreeState {
        &self.entry.state
    }

    /// Reads the files that differ from `HEAD` now, to store with the build planned next:
    /// a file edited while the build runs no longer matches its stored stat record.
    ///
    /// # Errors
    /// Reports a working tree whose status cannot be read.
    pub(crate) fn measured(mut self) -> Result<Self, RiftError> {
        self.tree = Repository::open(&self.entry.root)?.working_tree_rows()?;
        Ok(self)
    }

    /// Whether the stored state already matches the worktree: indexed at the commit `HEAD`
    /// names now, with the working tree the index read. Such a worktree, for example one
    /// released after the idle timeout or one left as it was at a restart, is not built
    /// again; a tree reset after an indexed edit is not current either, nor is one where too
    /// many files differed to store.
    pub(crate) fn is_current(&self) -> Result<bool, RiftError> {
        let WorktreeState::Indexed {
            head,
            tree: Some(tree),
            ..
        } = &self.entry.state
        else {
            return Ok(false);
        };
        if self.head.as_deref() != Some(head.as_str()) {
            return Ok(false);
        }
        Repository::open(&self.entry.root)?.working_tree_matches(tree)
    }

    /// Stores `state` as this worktree's state, keeping the activity stored now.
    pub(crate) fn store(&self, repository: &Path, state: WorktreeState) -> Result<(), RiftError> {
        set_worktree_state(
            repository,
            (self.entry.name.as_deref(), self.entry.created),
            state,
        )
    }

    /// Stores the finished build: indexed at the `HEAD` commit and the working tree read
    /// when the build was planned, with the totals the index holds.
    pub(crate) fn store_indexed(
        &self,
        repository: &Path,
        (symbols, edges): (u64, u64),
    ) -> Result<(), RiftError> {
        self.store(
            repository,
            WorktreeState::Indexed {
                head: self.head.clone().unwrap_or_default(),
                indexed_at: unix_millis(std::time::SystemTime::now()),
                tree: self.tree.clone(),
                symbols,
                edges,
            },
        )
    }
}

/// The worktree at `root` with the working tree it holds now, unless its stored state
/// already matches it. `None` also for a root that is no worktree of the repository.
fn unrecorded(repository: &Path, root: &Path) -> Result<Option<Wanted>, RiftError> {
    let Some(worktree) = wanted(repository, usize::MAX)?
        .into_iter()
        .find(|worktree| worktree.root() == root)
    else {
        return Ok(None);
    };
    if worktree.is_current()? {
        return Ok(None);
    }
    worktree.measured().map(Some)
}

/// Stores `worktree` as indexed with the `totals` its served index holds, unless `stop`
/// ended the workspace.
pub(crate) fn store_served(
    repository: &Path,
    worktree: &Wanted,
    totals: (u64, u64),
    stop: &CancellationToken,
) -> Result<(), RiftError> {
    let _order = SERVED.lock().unwrap_or_else(PoisonError::into_inner);
    if stop.is_cancelled() {
        return Ok(());
    }
    worktree.store_indexed(repository, totals)
}

/// Stores the worktree at `root` as not indexed: it left the index for a newer one, and its
/// workspace is stopped.
///
/// # Errors
/// Reports unreadable worktrees or stored state.
pub(crate) fn store_left(repository: &Path, root: &Path) -> Result<(), RiftError> {
    let _order = SERVED.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(entry) = worktree_states(repository)?
        .into_iter()
        .find(|entry| entry.root == root)
    else {
        return Ok(());
    };
    set_worktree_state(
        repository,
        (entry.name.as_deref(), entry.created),
        WorktreeState::NotIndexed,
    )
}

/// Stores the worktree at `root`, which a request had the server build, as indexed once its
/// index answers the current tree, and again after its own `HEAD` moved. `changed` signals a
/// move in any worktree of the repository. A request itself reads and writes no state. Ends
/// with `stop`.
pub(crate) async fn record_served_index(
    (repository, root): (PathBuf, PathBuf),
    server: RiftMcp,
    (stop, changed): (CancellationToken, Arc<Notify>),
) {
    let mut recorded = None;
    loop {
        // Enabled before the state is read: a `HEAD` move during the look wakes the next one.
        let moved = changed.notified();
        tokio::pin!(moved);
        moved.as_mut().enable();
        let outcome = tokio::select! {
            () = stop.cancelled() => return,
            outcome = record_moved((&repository, &root), &server, &stop, recorded.as_ref()) => {
                outcome
            }
        };
        match outcome {
            Ok(head) => recorded = Some(head),
            Err(error) => rift_tracing::warn!(
                component = "mcp",
                operation = "worktree.indexing",
                root = %root.display(),
                %error,
                "the served index could not be stored as the worktree's state"
            ),
        }
        tokio::select! {
            () = stop.cancelled() => return,
            () = moved => {}
        }
    }
}

/// Stores the index of the worktree at `root` unless its `HEAD` still names the commit of
/// the `recorded` look, and answers the commit it names. A move in another worktree reads no
/// working tree here.
async fn record_moved(
    (repository, root): (&Path, &Path),
    server: &RiftMcp,
    stop: &CancellationToken,
    recorded: Option<&Option<String>>,
) -> Result<Option<String>, RiftError> {
    let place = root.to_path_buf();
    let head = blocking(move || head_commit(&place)).await?;
    if recorded != Some(&head) {
        record_index(repository, root, server, stop).await?;
    }
    Ok(head)
}

/// The commit `HEAD` of the worktree at `root` names, `None` before its first commit.
fn head_commit(root: &Path) -> Result<Option<String>, RiftError> {
    let head = Repository::open(root)?.resolve("HEAD").ok();
    Ok(head.map(|head| head.commit_id()))
}

/// How often the files are compared with the index before its counts are stored as they are:
/// files edited without pause leave no moment at which both are the same.
pub(crate) const LOOKS_MAX: usize = 4;

/// Waits for the index of the worktree at `root` and stores it once, when the stored state
/// differs. The counts are those of an index that holds the files of the stored commit, or
/// after [`LOOKS_MAX`] comparisons those of the index served then.
async fn record_index(
    repository: &Path,
    root: &Path,
    server: &RiftMcp,
    stop: &CancellationToken,
) -> Result<(), RiftError> {
    let mut looks = 0;
    loop {
        looks += 1;
        let (before, held) = server.indexed().await;
        let places = (repository.to_path_buf(), root.to_path_buf());
        let Some(worktree) = blocking(move || unrecorded(&places.0, &places.1)).await? else {
            return Ok(());
        };
        let counts = match server.live_index().await {
            Some((after, counts)) if after == before => counts,
            // An edit between the two may be in the tree read above and not in the index.
            _ if looks < LOOKS_MAX => continue,
            _ => held,
        };
        let (repository, stop) = (repository.to_path_buf(), stop.clone());
        let totals = (counts.symbols, counts.edges);
        return blocking(move || store_served(&repository, &worktree, totals, &stop)).await;
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, RiftError> + Send + 'static,
) -> Result<T, RiftError> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        errors::server::read_unavailable()
            .operation("worktree state")
            .detail(error.to_string())
            .error()
    })?
}

/// The worktrees of the repository that holds `repository` the server keeps indexed: the
/// main worktree, which always counts, then the newest others, `limit` in all. A worktree
/// whose `HEAD` cannot be read is left out until a change of it is noticed.
///
/// # Errors
/// Reports unreadable worktrees or stored state.
pub(crate) fn wanted(repository: &Path, limit: usize) -> Result<Vec<Wanted>, RiftError> {
    let heads = Repository::open(repository)?
        .worktrees()?
        .into_iter()
        .filter(|worktree| worktree.unreadable().is_none())
        .map(|worktree| {
            (
                worktree.root().to_path_buf(),
                worktree
                    .head()
                    .map(rift_history::ResolvedRevision::commit_id),
            )
        })
        .collect::<Vec<(PathBuf, Option<String>)>>();
    Ok(worktree_states(repository)?
        .into_iter()
        .filter_map(|entry| {
            let (_, head) = heads.iter().find(|(root, _)| *root == entry.root)?;
            Some(Wanted {
                head: head.clone(),
                entry,
                tree: None,
            })
        })
        .take(limit.max(1))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn repository() -> Result<(tempfile::TempDir, PathBuf), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
        Ok((directory, main))
    }

    fn main_worktree(main: &Path) -> Result<Wanted, Box<dyn std::error::Error>> {
        wanted(main, 3)?
            .into_iter()
            .next()
            .ok_or_else(|| "the main worktree is listed".into())
    }

    /// A worktree indexed at its current commit with a clean tree is current; a moved
    /// commit or an edit makes it wanted again.
    #[test]
    fn a_stored_state_matching_head_and_tree_is_current() -> TestResult {
        let (_directory, main) = repository()?;
        let first = main_worktree(&main)?;
        assert!(!first.is_current()?, "no state is stored yet");
        first.measured()?.store_indexed(&main, (4, 2))?;
        assert!(main_worktree(&main)?.is_current()?);

        std::fs::write(
            main.join("lib.rs"),
            "pub fn amber() {}\npub fn cedar() {}\n",
        )?;
        assert!(
            !main_worktree(&main)?.is_current()?,
            "an edit is not indexed"
        );
        rift_history::fixture::commit_all(&main, "add cedar");
        assert!(
            !main_worktree(&main)?.is_current()?,
            "a new commit is not indexed"
        );
        main_worktree(&main)?
            .measured()?
            .store_indexed(&main, (5, 2))?;
        assert!(main_worktree(&main)?.is_current()?);
        std::fs::write(main.join("notes.rs"), "pub fn new() {}\n")?;
        assert!(
            !main_worktree(&main)?.is_current()?,
            "an untracked source file is not indexed"
        );
        Ok(())
    }

    /// A dirty tree indexed as it is stays current; an edit of it, and a reset to clean at
    /// the same commit, make it wanted again.
    #[test]
    fn an_unchanged_dirty_tree_is_current_and_a_reset_is_not() -> TestResult {
        let (_directory, main) = repository()?;
        std::fs::write(
            main.join("lib.rs"),
            "pub fn amber() {}\npub fn cedar() {}\n",
        )?;
        std::fs::write(main.join("notes.rs"), "pub fn new() {}\n")?;
        main_worktree(&main)?
            .measured()?
            .store_indexed(&main, (4, 2))?;
        assert!(
            main_worktree(&main)?.is_current()?,
            "the dirty tree is as indexed"
        );
        std::fs::write(
            main.join("notes.rs"),
            "pub fn new() {}\npub fn newer() {}\n",
        )?;
        assert!(
            !main_worktree(&main)?.is_current()?,
            "an edit of an untracked file"
        );
        main_worktree(&main)?
            .measured()?
            .store_indexed(&main, (5, 2))?;
        assert!(main_worktree(&main)?.is_current()?);
        rift_history::fixture::git(&main, &["checkout", "-q", "--", "lib.rs"]);
        std::fs::remove_file(main.join("notes.rs"))?;
        assert!(
            !main_worktree(&main)?.is_current()?,
            "reset to clean at the same commit"
        );
        Ok(())
    }

    /// A stored state that matches the worktree is not written again; a changed tree and a
    /// new commit are.
    #[test]
    fn a_served_index_is_stored_only_when_the_state_differs() -> TestResult {
        let (_directory, main) = repository()?;
        let stop = CancellationToken::new();
        let first = unrecorded(&main, &main)?.ok_or("no state is stored yet")?;
        store_served(&main, &first, (4, 2), &stop)?;
        assert!(unrecorded(&main, &main)?.is_none());

        std::fs::write(main.join("lib.rs"), "pub fn cedar() {}\n")?;
        let edited = unrecorded(&main, &main)?.ok_or("an edit changes the tree")?;
        store_served(&main, &edited, (4, 2), &stop)?;
        assert!(unrecorded(&main, &main)?.is_none());
        rift_history::fixture::commit_all(&main, "rename amber");
        assert!(unrecorded(&main, &main)?.is_some(), "a new commit");
        Ok(())
    }

    /// The commit a look compares follows the worktree's own `HEAD`: a commit moves it, an
    /// edit does not.
    #[test]
    fn a_look_follows_the_head_of_its_worktree() -> TestResult {
        let (_directory, main) = repository()?;
        let first = head_commit(&main)?;
        assert!(first.is_some());
        std::fs::write(main.join("lib.rs"), "pub fn cedar() {}\n")?;
        assert_eq!(head_commit(&main)?, first, "an edit");
        rift_history::fixture::commit_all(&main, "rename amber");
        assert_ne!(head_commit(&main)?, first, "a commit");
        Ok(())
    }

    /// The leaving of a stopped workspace stands: its index is not stored after it.
    #[test]
    fn a_stopped_workspace_stores_nothing_after_it_left() -> TestResult {
        let (_directory, main) = repository()?;
        let stop = CancellationToken::new();
        let served = unrecorded(&main, &main)?.ok_or("no state is stored yet")?;
        store_served(&main, &served, (4, 2), &stop)?;
        stop.cancel();
        store_left(&main, &main)?;
        store_served(&main, &served, (4, 2), &stop)?;
        assert_eq!(*main_worktree(&main)?.state(), WorktreeState::NotIndexed);
        Ok(())
    }

    /// A state write keeps the activity a later move stored.
    #[test]
    fn a_state_write_keeps_newer_activity() -> TestResult {
        let (_directory, main) = repository()?;
        let parent = tempfile::tempdir()?;
        let path = parent.path().join("agent-a");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                path.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        let planned = wanted(&main, 3)?
            .into_iter()
            .nth(1)
            .ok_or("the linked worktree is listed")?;
        let created = planned.entry.created;
        crate::index_management::set_worktree_activity(
            &main,
            (Some("agent-a"), created),
            planned.activity() + 5_000,
        )?;
        planned.store(&main, WorktreeState::Indexing { percent: 40 })?;
        planned.clone().measured()?.store_indexed(&main, (1, 1))?;
        let stored = wanted(&main, 3)?
            .into_iter()
            .nth(1)
            .ok_or("the linked worktree is listed")?;
        assert_eq!(stored.activity(), planned.activity() + 5_000);
        assert!(matches!(stored.state(), WorktreeState::Indexed { .. }));
        Ok(())
    }

    /// A worktree with a null `HEAD`, as `git worktree add` writes it first, is not wanted
    /// and takes no place; once its `HEAD` names a commit it is wanted.
    #[test]
    fn a_worktree_with_a_null_head_is_wanted_once_it_can_be_read() -> TestResult {
        let (_directory, main) = repository()?;
        let parent = tempfile::tempdir()?;
        let path = parent.path().join("agent-a");
        let agent = path.to_str().ok_or("temporary path is UTF-8")?;
        rift_history::fixture::git(&main, &["worktree", "add", "-q", "--detach", agent, "HEAD"]);
        let head = main.join(".git/worktrees/agent-a/HEAD");
        let written = std::fs::read_to_string(&head)?;

        std::fs::write(&head, format!("{}\n", "0".repeat(40)))?;
        let readable = wanted(&main, 16)?;
        assert_eq!(readable.len(), 1);
        assert_eq!(readable[0].root(), main);

        std::fs::write(&head, written)?;
        assert_eq!(wanted(&main, 16)?.len(), 2);
        Ok(())
    }

    /// The main worktree counts toward the limit and comes first, then the newest.
    #[test]
    fn the_main_worktree_counts_and_the_limit_keeps_the_newest() -> TestResult {
        let (_directory, main) = repository()?;
        let parent = tempfile::tempdir()?;
        for name in ["agent-a", "codex-1"] {
            let path = parent.path().join(name);
            rift_history::fixture::git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    path.to_str().ok_or("temporary path is UTF-8")?,
                    "HEAD",
                ],
            );
        }
        let all = wanted(&main, 16)?;
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].root(), main);
        let limited = wanted(&main, 2)?;
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0].root(), main);
        assert_eq!(limited[1].root(), all[1].root());
        Ok(())
    }
}
