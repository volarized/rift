//! Which worktrees the server indexes in the background: the main worktree and the newest
//! others, up to the `[server] workspaces` limit, and what each one's stored state says
//! about its build.

use std::path::{Path, PathBuf};

use rift_error::RiftError;
use rift_history::Repository;

use crate::index_management::{
    WorktreeEntry, WorktreeState, set_worktree_state, unix_millis, worktree_states,
};

/// One worktree the server keeps indexed.
#[derive(Clone, Debug)]
pub(crate) struct Wanted {
    entry: WorktreeEntry,
    head: Option<String>,
    /// The working tree identity read when the build was planned; see [`Self::measured`].
    tree: Option<String>,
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

    /// Reads the identity of the working tree now, to store with the build planned next:
    /// a file edited while the build runs makes the stored identity differ.
    ///
    /// # Errors
    /// Reports a working tree whose status cannot be read.
    pub(crate) fn measured(mut self) -> Result<Self, RiftError> {
        self.tree = Some(Repository::open(&self.entry.root)?.working_tree_identity()?);
        Ok(self)
    }

    /// Whether the stored state already matches the worktree: indexed at the commit `HEAD`
    /// names now, with the working tree the index read. Such a worktree, for example one
    /// released after the idle timeout or one left as it was at a restart, is not built
    /// again; a tree reset after an indexed edit is not current either.
    pub(crate) fn is_current(&self) -> Result<bool, RiftError> {
        let WorktreeState::Indexed { head, tree, .. } = &self.entry.state else {
            return Ok(false);
        };
        if self.head.as_deref() != Some(head.as_str()) {
            return Ok(false);
        }
        Ok(Repository::open(&self.entry.root)?.working_tree_identity()? == *tree)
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
                tree: self.tree.clone().unwrap_or_default(),
                symbols,
                edges,
            },
        )
    }
}

/// The worktrees of the repository that holds `repository` the server keeps indexed: the
/// main worktree, which always counts, then the newest others, `limit` in all.
///
/// # Errors
/// Reports unreadable worktrees or stored state.
pub(crate) fn wanted(repository: &Path, limit: usize) -> Result<Vec<Wanted>, RiftError> {
    let heads = Repository::open(repository)?
        .worktrees()?
        .into_iter()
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
        .take(limit.max(1))
        .map(|entry| Wanted {
            head: heads
                .iter()
                .find(|(root, _)| *root == entry.root)
                .and_then(|(_, head)| head.clone()),
            entry,
            tree: None,
        })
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
