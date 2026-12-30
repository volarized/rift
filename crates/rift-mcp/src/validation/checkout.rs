//! Whether Git still writes a checkout that has no index yet.
//!
//! `git worktree add` takes `index.lock` before the first file it writes and releases it
//! after the last. The lock is an empty file meanwhile, so only the files tell whether Git
//! still works or died: a look reads when a bounded number of them were written, spread
//! evenly over the commit, and two looks show whether Git wrote between them.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use rift_error::RiftError;
use rift_history::Repository;

use super::background::{LockSight, lock_stat};

/// Most files one look reads.
const LOOK_FILES_MAX: usize = 1024;

/// Whether Git writes the checkout whose index lock is at `lock`: the lock is held, or
/// `git worktree add` has not reached the files yet.
///
/// That command keeps a file `locked` beside the lock from its start to its end, and writes
/// the index before it removes that file; the two are read in that order. A worktree that
/// `git worktree lock` locked is `locked` too, and has an index.
pub(super) fn written_sight(lock: &Path) -> Result<LockSight, RiftError> {
    if let Some(stat) = lock_stat(lock)? {
        return Ok(LockSight::Held(Some(stat)));
    }
    let is_started = lock.with_file_name("locked").exists();
    if is_started && !lock.with_file_name("index").exists() {
        return Ok(LockSight::Held(None));
    }
    Ok(LockSight::Absent)
}

/// When files of a checkout were written last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CheckoutLook {
    files: Arc<Vec<PathBuf>>,
    /// For each of `files`, its modification time, or `None` where it is absent.
    written: Vec<Option<SystemTime>>,
}

impl CheckoutLook {
    /// Looks at files of the commit `HEAD` names below `root`; `None` while it names none
    /// that can be read.
    pub(super) fn first(root: &Path) -> Option<Self> {
        let repository = Repository::open(root).ok()?;
        let head = repository.resolve("HEAD").ok()?;
        let files = repository.tree_files(&head, &|_| true).ok()?;
        let step = files.len().div_ceil(LOOK_FILES_MAX).max(1);
        let looked_at = files.iter().step_by(step);
        let paths = looked_at.map(|file| root.join(file.path())).collect();
        Some(Self::of(Arc::new(paths)))
    }

    /// Looks at the same files now.
    pub(super) fn again(&self) -> Self {
        Self::of(Arc::clone(&self.files))
    }

    fn of(files: Arc<Vec<PathBuf>>) -> Self {
        let written = files
            .iter()
            .map(|file| std::fs::symlink_metadata(file).ok()?.modified().ok())
            .collect();
        Self { files, written }
    }
}

#[cfg(test)]
mod tests {
    use rift_history::fixture::{commit_all, git, init};

    use super::*;

    /// `--lock --no-checkout` leaves a worktree as `git worktree add` holds it before the
    /// first file: `locked`, without `index.lock` and without an index. Once it has an index
    /// it is only one the user locked.
    #[test]
    fn a_worktree_without_an_index_is_written_and_a_locked_one_is_not()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().join("main");
        let linked = directory.path().join("linked");
        std::fs::create_dir(&main)?;
        init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn lib() {}\n")?;
        commit_all(&main, "add the source");
        let target = linked.display().to_string();
        git(
            &main,
            &[
                "worktree",
                "add",
                "--detach",
                "--lock",
                "--no-checkout",
                &target,
            ],
        );
        let lock = Repository::open(&linked)?.index_lock_path();
        assert!(!lock.exists());
        assert_eq!(written_sight(&lock)?, LockSight::Held(None));
        let before = CheckoutLook::first(&linked).ok_or("HEAD names the commit")?;
        assert_eq!(before, before.again(), "Git wrote nothing");

        git(&linked, &["reset", "--quiet", "--hard"]);
        assert!(lock.with_file_name("locked").exists());
        assert_eq!(written_sight(&lock)?, LockSight::Absent);
        assert_ne!(before, before.again(), "Git wrote the source");
        Ok(())
    }
}
