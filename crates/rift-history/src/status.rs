//! The files where a working tree differs from its `HEAD` commit, told by stat records alone.
//!
//! Git's own status hashes a tracked file whose stat record cannot prove that it holds the
//! staged blob: one touched since, or one written in the second its index was written, as a
//! checkout writes its last files. Here such a file is listed, or passed over where the
//! caller asks for it, and no file is read.

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use gix::bstr::{BStr, BString};
use gix::status::index_worktree;
use gix::status::plumbing::index_as_worktree::traits::{CompareBlobs, ReadData, SubmoduleStatus};
use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
use gix::status::plumbing::index_as_worktree_with_renames::{Entry, VisitEntry};
use gix::status::tree_index::TrackRenames;
use rift_core::FileStat;
use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_error::{RiftError, errors};

use crate::Repository;
use crate::git_index::StatComparison;

/// What a status does with a racy file: one whose stat record equals its index entry, but
/// that was written no earlier than the index file, so a later write could have left the
/// same record.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RacyFiles {
    /// The file is listed, since its record proves nothing.
    Listed,
    /// The file is passed over as unchanged.
    PassedOver,
}

impl Repository {
    /// The paths below the working tree's root that differ from the `HEAD` commit: staged
    /// changes, tracked files whose stat record differs from their index entry, and
    /// untracked files that are not ignored, whatever `status.showUntrackedFiles` says.
    /// Rift's own state folder is left out. Reads and hashes no file.
    pub(crate) fn changed_paths(&self, racy: RacyFiles) -> Result<BTreeSet<BString>, RiftError> {
        let unreadable = |error: gix::Error| {
            errors::history::storage()
                .operation("read working tree status")
                .detail(&error)
                .error()
        };
        let index = self.inner.index_or_empty().map_err(unreadable)?;
        let options = self.inner.stat_options().map_err(unreadable)?;
        let comparison = std::fs::metadata(self.inner.index_path())
            .ok()
            .map(|metadata| StatComparison::new(options, &FileStat::of(&metadata)));
        let head = self.inner.head_tree_id_or_empty().map_err(unreadable)?;
        let mut paths = BTreeSet::new();
        self.inner
            .tree_index_status(
                &head,
                &index,
                None,
                TrackRenames::Disabled,
                |change, _, _| {
                    paths.insert(change.location().to_owned());
                    Ok(ControlFlow::Continue(()))
                },
            )
            .map_err(unreadable)?;
        let walk = self
            .inner
            .dirwalk_options()
            .map_err(unreadable)?
            .emit_untracked(gix::dir::walk::EmissionMode::Matching);
        self.inner
            .index_worktree_status(
                &index,
                None::<&str>,
                &mut Listing {
                    paths: &mut paths,
                    racy,
                    comparison,
                    index: &index,
                    worktree_root: self.worktree_root(),
                },
                StatAlone,
                NoSubmodules,
                &mut gix::progress::Discard,
                &AtomicBool::new(false),
                index_worktree::Options {
                    dirwalk_options: Some(walk),
                    ..index_worktree::Options::default()
                },
            )
            .map_err(unreadable)?;
        paths.retain(|path| {
            !path
                .split(|byte| *byte == b'/')
                .any(|component| component.eq_ignore_ascii_case(RIFT_STATE_DIRECTORY.as_bytes()))
        });
        Ok(paths)
    }
}

/// Collects the paths a status reports.
struct Listing<'a> {
    paths: &'a mut BTreeSet<BString>,
    racy: RacyFiles,
    /// Absent without an index file, which then has no entry to compare.
    comparison: Option<StatComparison>,
    index: &'a gix::index::State,
    worktree_root: &'a Path,
}

impl Listing<'_> {
    /// Whether the tracked file at `path`, whose stat record Git's comparison by the second
    /// left open, is unchanged under [`StatComparison`].
    fn unchanged(&self, entry: &gix::index::Entry, path: &BStr) -> bool {
        let Some(comparison) = self.comparison else {
            return false;
        };
        let Ok(relative) = gix::path::from_bstr(path) else {
            return false;
        };
        let file = self.worktree_root.join(relative);
        let Ok(metadata) = gix::index::fs::Metadata::from_path_no_follow(&file) else {
            return false;
        };
        match self.racy {
            RacyFiles::Listed => comparison.proves(self.index, entry, &metadata),
            RacyFiles::PassedOver => comparison.matches(entry, &metadata),
        }
    }
}

impl<'index> VisitEntry<'index> for Listing<'_> {
    type ContentChange = ();
    type SubmoduleStatus = ();

    fn visit_entry(&mut self, visited: Entry<'index, (), ()>) {
        if let Entry::Modification {
            entry,
            rela_path,
            status:
                EntryStatus::Change(Change::Modification {
                    executable_bit_changed: false,
                    ..
                }),
            ..
        } = &visited
            && self.unchanged(entry, rela_path)
        {
            return;
        }
        self.paths
            .insert(visited.destination_rela_path().to_owned());
    }
}

/// Reports each file whose stat record left its content open as changed, without reading it.
#[derive(Clone)]
struct StatAlone;

impl CompareBlobs for StatAlone {
    type Output = ();

    fn compare_blobs<'a, 'b>(
        &mut self,
        _entry: &gix::index::Entry,
        _worktree_blob_size: u64,
        _data: impl ReadData<'a>,
        _buffer: &mut Vec<u8>,
    ) -> gix::Result<Option<()>> {
        Ok(Some(()))
    }
}

/// Reports no change inside a submodule.
#[derive(Clone)]
struct NoSubmodules;

impl SubmoduleStatus for NoSubmodules {
    type Output = ();

    fn status(&mut self, _entry: &gix::index::Entry, _path: &BStr) -> gix::Result<Option<()>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use crate::Repository;
    use crate::fixture::{commit_all, git, init};

    /// Writes `path` with a modification time `seconds` from now.
    fn write_at(root: &Path, path: &str, text: &str, seconds: i64) {
        let absolute = root.join(path);
        fs::write(&absolute, text).expect("fixture file");
        let distance = Duration::from_secs(seconds.unsigned_abs());
        let time = if seconds < 0 {
            SystemTime::now() - distance
        } else {
            SystemTime::now() + distance
        };
        fs::File::options()
            .write(true)
            .open(&absolute)
            .expect("fixture handle")
            .set_modified(time)
            .expect("modification time");
    }

    fn changes(root: &Path) -> Vec<String> {
        Repository::open(root)
            .expect("open")
            .working_tree_changes()
            .expect("status")
            .into_iter()
            .collect()
    }

    /// Only a comparison of the bytes could tell a touched file from an edited one.
    #[test]
    fn a_touched_file_is_listed_until_git_refreshes_its_index() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        init(root);
        write_at(root, "lib.rs", "pub fn beacon() {}\n", -120);
        commit_all(root, "initial");
        assert!(changes(root).is_empty());
        write_at(root, "lib.rs", "pub fn beacon() {}\n", -60);
        assert_eq!(changes(root), ["lib.rs"]);
        git(root, &["update-index", "-q", "--refresh"]);
        assert!(changes(root).is_empty());
    }

    #[test]
    fn a_racy_file_is_no_change_and_has_a_row() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        init(root);
        write_at(root, "settled.rs", "pub fn settled() {}\n", -60);
        write_at(root, "racy.rs", "pub fn racy() {}\n", 60);
        commit_all(root, "initial");
        assert!(changes(root).is_empty());
        let repository = Repository::open(root).expect("open");
        let rows = repository
            .working_tree_rows()
            .expect("status")
            .expect("few files differ");
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["racy.rs"]);
        assert!(repository.working_tree_matches(&rows).expect("status"));
        write_at(root, "racy.rs", "pub fn RACY() {}\n", 90);
        assert!(!repository.working_tree_matches(&rows).expect("status"));
    }

    #[test]
    fn a_staged_rename_lists_both_paths() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        init(root);
        write_at(root, "before.rs", "pub fn beacon() {}\n", -60);
        commit_all(root, "initial");
        git(root, &["mv", "before.rs", "after.rs"]);
        assert_eq!(changes(root), ["after.rs", "before.rs"]);
    }

    #[test]
    fn a_repository_without_a_commit_lists_its_files() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        init(root);
        write_at(root, "new.rs", "pub fn new() {}\n", -60);
        assert_eq!(changes(root), ["new.rs"]);
        git(root, &["add", "new.rs"]);
        assert_eq!(changes(root), ["new.rs"]);
    }
}
