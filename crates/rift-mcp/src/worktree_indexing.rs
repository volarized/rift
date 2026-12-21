//! Which worktrees the server indexes in the background: the main worktree and the newest
//! others, up to the `[server] workspaces` limit, and what each one's stored state says
//! about its build.

use std::path::{Path, PathBuf};

use rift_error::RiftError;
use rift_history::Repository;

use crate::index_management::{
    WorktreeEntry, WorktreeRecord, WorktreeState, unix_millis, worktree_states,
    write_worktree_record,
};

/// One worktree the server keeps indexed.
#[derive(Clone, Debug)]
pub(crate) struct Wanted {
    entry: WorktreeEntry,
    head: Option<String>,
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

    /// Whether the stored state already matches the worktree: indexed at the commit `HEAD`
    /// names now, with a working tree equal to it. Such a worktree, for example one
    /// released after the idle timeout, is not built again.
    pub(crate) fn is_current(&self) -> Result<bool, RiftError> {
        let WorktreeState::Indexed { head, .. } = &self.entry.state else {
            return Ok(false);
        };
        if self.head.as_deref() != Some(head.as_str()) {
            return Ok(false);
        }
        Repository::open(&self.entry.root)?.is_clean()
    }

    /// Stores `state` as this worktree's state, keeping its activity.
    pub(crate) fn store(&self, repository: &Path, state: WorktreeState) -> Result<(), RiftError> {
        write_worktree_record(
            repository,
            &WorktreeRecord {
                name: self.entry.name.clone(),
                created: self.entry.created,
                activity: self.entry.activity,
                state,
            },
        )
    }

    /// Stores the finished build: indexed at the `HEAD` commit read when the build was
    /// planned, with the totals the index holds.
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
        first.store_indexed(&main, (4, 2))?;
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
        main_worktree(&main)?.store_indexed(&main, (5, 2))?;
        assert!(main_worktree(&main)?.is_current()?);
        std::fs::write(main.join("notes.rs"), "pub fn new() {}\n")?;
        assert!(
            !main_worktree(&main)?.is_current()?,
            "an untracked source file is not indexed"
        );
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
