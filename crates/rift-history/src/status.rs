//! The files where a working tree differs from its `HEAD` commit, told by stat records alone.
//!
//! Git's own status hashes a tracked file whose stat record cannot prove that it holds the
//! staged blob: one touched since, or one written in the second its index was written, as a
//! checkout writes its last files. Here such a file is listed, or passed over where the
//! caller asks for it, and no file is read.

use std::collections::BTreeSet;
use std::io::Read;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use gix::bstr::{BStr, BString, ByteSlice as _};
use gix::status::index_worktree;
use gix::status::plumbing::index_as_worktree::traits::{CompareBlobs, ReadData, SubmoduleStatus};
use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
use gix::status::plumbing::index_as_worktree_with_renames::{Entry, VisitEntry};
use gix::status::tree_index::TrackRenames;
use rift_core::FileStat;
use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_error::{RiftError, errors};

use crate::git_index::StatComparison;
use crate::spelling::{FolderNames, served_form};
use crate::{Repository, ResolvedRevision, TreeFile, WorkingForm, WorkingForms};

const STATUS_OPERATION: &str = "index.status";

/// Most checkouts with files that are not compared one process writes to its log.
const UNDECIDED_LOGGED_MAX: usize = 256;

static UNDECIDED: rift_tracing::Mentions =
    rift_tracing::Mentions::new(STATUS_OPERATION, UNDECIDED_LOGGED_MAX);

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
        let unreadable = |error: gix::Error| unreadable_status(&error);
        let index = self.inner.index_or_empty().map_err(unreadable)?;
        let options = self.inner.stat_options().map_err(unreadable)?;
        let comparison = std::fs::metadata(self.inner.index_path())
            .ok()
            .map(|metadata| StatComparison::new(options, &FileStat::of(&metadata)));
        let head = self.inner.head_tree_id_or_empty().map_err(unreadable)?;
        let mut paths = self.staged_paths(&head, &index)?;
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

    /// The paths where `index` differs from `tree`.
    fn staged_paths(
        &self,
        tree: &gix::oid,
        index: &gix::index::State,
    ) -> Result<BTreeSet<BString>, RiftError> {
        let mut paths = BTreeSet::new();
        self.inner
            .tree_index_status(tree, index, None, TrackRenames::Disabled, |change, _, _| {
                paths.insert(change.location().to_owned());
                Ok(ControlFlow::Continue(()))
            })
            .map_err(|error| unreadable_status(&error))?;
        Ok(paths)
    }

    /// Whether the working tree holds another content than `head`, its `HEAD` commit, in a file
    /// whose path `is_visible` accepts: one edited, added or deleted since, staged or not. The
    /// workspace is the whole working tree. No folder is listed: of the files that Git does not
    /// track, those at the paths `known` count.
    ///
    /// The bytes of a file are compared where its stat record does not prove it unchanged, up
    /// to the first file that differs. Links and submodules are passed over. So is a file whose
    /// bytes cannot be compared: one larger than `bytes_max`, one that Git converts with a
    /// program of its own, or one that this process cannot open. The log says once for a checkout
    /// how many. Once `cancelled` answers true, no more files are looked at.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an unreadable index, commit or attribute file.
    pub fn holds_edits(
        &self,
        head: &ResolvedRevision,
        known: &[&str],
        is_visible: &dyn Fn(&str) -> bool,
        bytes_max: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, RiftError> {
        let unreadable = |error: gix::Error| unreadable_status(&error);
        let index = self.inner.index_or_empty().map_err(unreadable)?;
        let options = self.inner.stat_options().map_err(unreadable)?;
        let comparison = std::fs::metadata(self.inner.index_path())
            .ok()
            .map(|metadata| StatComparison::new(options, &FileStat::of(&metadata)));
        let mut files = SavedFiles {
            repository: self,
            tree: self.commit_tree(head)?,
            names: FolderNames::default(),
            bytes_max,
            forms: None,
            undecided: 0,
        };
        let staged = self.staged_paths(&files.tree.id, &index)?;
        let is_open = |entry: &gix::index::Entry| {
            comparison.is_some_and(|comparison| {
                comparison.leaves_open(&index, entry, self.worktree_root())
            })
        };
        // A question that nobody waits for ends at the next entry.
        let open = index
            .entries()
            .iter()
            .filter(|entry| cancelled() || is_open(entry))
            .map(|entry| entry.path(&index));
        let untracked = known
            .iter()
            .filter(|path| cancelled() || !is_tracked(&index, path))
            .map(|path| path.as_bytes().as_bstr());
        for path in staged
            .iter()
            .map(|path| path.as_bstr())
            .chain(open)
            .chain(untracked)
        {
            if cancelled() {
                return Ok(false);
            }
            let Ok(path) = std::str::from_utf8(path) else {
                continue;
            };
            if is_visible(path) && files.differs(path)? {
                return Ok(true);
            }
        }
        let root = self.worktree_root().display();
        if files.undecided > 0 && UNDECIDED.first(&root.to_string()) {
            rift_tracing::warn!(
                component = "index",
                operation = STATUS_OPERATION,
                root = %root,
                files = files.undecided,
                "files that may be edited are not compared with their commit"
            );
        }
        Ok(false)
    }

    /// Whether the workspace file saved at `path`, as Git spells it, holds another content than
    /// `committed`. Its bytes are read and compared in the form Git stores, with the conversions
    /// `forms` keeps for the next file.
    ///
    /// None where that is not told: for a file that is saved or committed with more than
    /// `bytes_max` bytes, one that Git converts with a program of its own, and one that this
    /// process cannot open.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an unreadable object store, index or attribute file.
    pub fn saved_file_differs<'a>(
        &'a self,
        (path, committed): (&str, &TreeFile),
        bytes_max: usize,
        forms: &mut Option<WorkingForms<'a>>,
    ) -> Result<Option<bool>, RiftError> {
        if self.blob_length(committed)? > bytes_max as u64 {
            return Ok(None);
        }
        let Some(saved) = saved_bytes(&self.root().join(path), bytes_max) else {
            return Ok(None);
        };
        let committed = self.blob_bytes(committed, bytes_max)?;
        if saved == committed {
            return Ok(Some(false));
        }
        let forms = match forms {
            Some(forms) => forms,
            unbuilt => unbuilt.insert(self.working_forms()?),
        };
        Ok(match forms.repository_form(path, &saved)? {
            WorkingForm::Converted(bytes) => Some(bytes != committed),
            WorkingForm::Filtered { .. } | WorkingForm::Encoded { .. } => None,
        })
    }
}

/// The bytes of the file saved at `path`. None for one with more than `bytes_max`, also when it
/// grows while it is read, for one that this process cannot open, and where no file is.
#[must_use]
pub fn saved_bytes(path: &Path, bytes_max: usize) -> Option<Vec<u8>> {
    // Asked before the file is opened: opening a named pipe waits for its writer.
    let found = std::fs::metadata(path).ok()?;
    if !found.is_file() || found.len() > bytes_max as u64 {
        return None;
    }
    read_at_most(std::fs::File::open(path).ok()?, bytes_max)
}

/// The bytes of `reader`, and none where it holds more than `bytes_max`: one more is read at most.
fn read_at_most(reader: impl Read, bytes_max: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take((bytes_max as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= bytes_max).then_some(bytes)
}

fn unreadable_status(error: &gix::Error) -> RiftError {
    errors::history::storage()
        .operation("read working tree status")
        .detail(error)
        .error()
}

/// Whether `index` names the file at `path`, or a submodule that the file is inside.
fn is_tracked(index: &gix::index::State, path: &str) -> bool {
    path.match_indices('/')
        .map(|(end, _)| &path[..end])
        .chain([path])
        .any(|path| index.entry_by_path(path.as_bytes().as_bstr()).is_some())
}

/// The files of a working tree, compared one by one with those of a commit.
struct SavedFiles<'a> {
    repository: &'a Repository,
    tree: gix::Tree<'a>,
    names: FolderNames,
    bytes_max: usize,
    /// The conversions of Git, built for the first file whose bytes differ.
    forms: Option<WorkingForms<'a>>,
    /// The files that cannot be compared.
    undecided: usize,
}

impl SavedFiles<'_> {
    /// Whether the file saved at `path`, as Git spells it, is another one than the commit holds.
    fn differs(&mut self, path: &str) -> Result<bool, RiftError> {
        use std::io::ErrorKind::{NotADirectory, NotFound};

        let served = served_form(path);
        let committed = self
            .repository
            .served_file((&self.tree, &self.names), served.as_deref().unwrap_or(path))?;
        let file = self.repository.worktree_root().join(path);
        let saved = match std::fs::symlink_metadata(&file) {
            Ok(metadata) => Some(metadata).filter(std::fs::Metadata::is_file),
            Err(error) if matches!(error.kind(), NotFound | NotADirectory) => None,
            // In a folder that cannot be opened, whether the file is there is not known.
            Err(_) => {
                self.undecided += 1;
                return Ok(false);
            }
        };
        let committed = match (committed, saved) {
            (None, None) => return Ok(false),
            (Some(committed), Some(_)) => committed,
            _ => return Ok(true),
        };
        let compared = (path, &committed);
        let differs =
            self.repository
                .saved_file_differs(compared, self.bytes_max, &mut self.forms)?;
        self.undecided += usize::from(differs.is_none());
        Ok(differs.unwrap_or(false))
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
    use std::io::Read as _;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use crate::Repository;
    use crate::fixture::{commit_all, git, init};

    /// A file can grow between the look at its length and its end.
    #[test]
    fn no_more_than_one_byte_above_the_limit_is_read() {
        let whole = super::read_at_most(b"abc".as_slice(), 3);
        assert_eq!(whole.as_deref(), Some(b"abc".as_slice()));
        let mut grown = std::io::repeat(0).take(10);
        assert_eq!(super::read_at_most(&mut grown, 3), None);
        assert_eq!(grown.limit(), 6, "four of the ten bytes are read");
    }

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

    /// Whether `root` holds edits, asked with the untracked file `added.rs`.
    fn holds_edits(root: &Path, is_visible: &dyn Fn(&str) -> bool) -> bool {
        let repository = Repository::open(root).expect("open");
        let head = repository.resolve("HEAD").expect("a commit");
        repository
            .holds_edits(&head, &["added.rs"], is_visible, 64, &|| false)
            .expect("status")
    }

    #[test]
    fn an_edit_is_told_by_the_bytes_of_a_visible_file() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        init(root);
        write_at(root, "lib.rs", "pub fn beacon() {}\n", -120);
        write_at(root, ".gitattributes", "*.txt text eol=lf\n", -120);
        write_at(root, "notes.txt", "one\ntwo\n", -120);
        commit_all(root, "initial");
        write_at(root, "lib.rs", "pub fn beacon() {}\n", -60);
        write_at(root, "notes.txt", "one\r\ntwo\r\n", -60);
        assert_eq!(changes(root), ["lib.rs", "notes.txt"]);
        assert!(!holds_edits(root, &|_| true), "the same content");
        write_at(root, "lib.rs", "pub fn beacon() -> u8 { 1 }\n", -30);
        assert!(holds_edits(root, &|_| true));
        assert!(!holds_edits(root, &|path| path != "lib.rs"));
        write_at(root, "lib.rs", "pub fn beacon() {}\n", -20);
        write_at(root, "added.rs", "pub fn added() {}\n", -20);
        assert!(holds_edits(root, &|_| true), "a new file");
        fs::remove_file(root.join("added.rs")).expect("remove the new file");
        assert!(!holds_edits(root, &|_| true));
        fs::remove_file(root.join("lib.rs")).expect("remove the committed file");
        assert!(holds_edits(root, &|_| true), "a deleted file");
    }

    /// A repository inside, whose files its own status tells, and a file past the bound.
    #[test]
    fn a_file_that_is_not_compared_is_no_edit() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        init(root);
        write_at(root, "long.txt", &"a".repeat(100), -120);
        commit_all(root, "initial");
        write_at(root, "long.txt", &"b".repeat(100), -60);
        let inner = root.join("inner");
        fs::create_dir(&inner).expect("inner folder");
        init(&inner);
        write_at(&inner, "own.rs", "pub fn own() {}\n", -60);
        commit_all(&inner, "inner");
        git(root, &["add", "inner"]);
        write_at(&inner, "own.rs", "pub fn edited() {}\n", -30);
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("capture records");
        let repository = Repository::open(root).expect("open");
        let head = repository.resolve("HEAD").expect("a commit");
        for _ in 0..2 {
            let edited = repository.holds_edits(&head, &["inner/own.rs"], &|_| true, 64, &|| false);
            assert!(!edited.expect("status"));
        }
        let records = drain.queued_records();
        assert_eq!(records.len(), 1, "the long file is named once: {records:?}");
    }

    /// A file is deleted where nothing is found, and not where its folder cannot be opened.
    #[cfg(unix)]
    #[test]
    fn a_file_in_a_closed_folder_is_no_deleted_one() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        init(root);
        let folder = root.join("src");
        fs::create_dir(&folder).expect("fixture folder");
        write_at(root, "src/lib.rs", "pub fn beacon() {}\n", -120);
        commit_all(root, "initial");
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("capture records");
        for mode in [0o000, 0o444] {
            fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).expect("close folder");
            let edited = holds_edits(root, &|_| true);
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).expect("open folder");
            assert!(!edited, "{mode:o}");
        }
        let records = drain.queued_records();
        assert_eq!(records.len(), 1, "{records:?}");
        fs::remove_dir_all(&folder).expect("remove folder");
        assert!(holds_edits(root, &|_| true), "a deleted folder");
    }

    /// No entry after the end is looked at, so the edit of the last one is not found.
    #[test]
    fn a_comparison_nobody_waits_for_ends_among_the_files() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        init(root);
        for number in 0..10 {
            write_at(
                root,
                &format!("file{number}.rs"),
                "pub fn beacon() {}\n",
                -120,
            );
        }
        commit_all(root, "initial");
        write_at(root, "file9.rs", "pub fn edited() {}\n", -60);
        assert!(holds_edits(root, &|_| true));
        let asked = std::cell::Cell::new(0);
        let cancelled = || {
            asked.set(asked.get() + 1);
            asked.get() > 3
        };
        let repository = Repository::open(root).expect("open");
        let head = repository.resolve("HEAD").expect("a commit");
        let edited = repository.holds_edits(&head, &[], &|_| true, 64, &cancelled);
        assert!(!edited.expect("status"));
        assert!(asked.get() < 10, "{} questions", asked.get());
    }

    /// The tracked files among the known ones are passed over one by one.
    #[test]
    fn a_comparison_nobody_waits_for_ends_among_the_known_files() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        init(root);
        write_at(root, "lib.rs", "pub fn beacon() {}\n", -120);
        commit_all(root, "initial");
        write_at(root, "added.rs", "pub fn added() {}\n", -60);
        let mut known = vec!["lib.rs"; 10];
        known.push("added.rs");
        let asked = std::cell::Cell::new(0);
        let cancelled = || {
            asked.set(asked.get() + 1);
            asked.get() > 3
        };
        let repository = Repository::open(root).expect("open");
        let head = repository.resolve("HEAD").expect("a commit");
        let edited = repository.holds_edits(&head, &known, &|_| true, 64, &cancelled);
        assert!(!edited.expect("status"));
        assert!(asked.get() < 10, "{} questions", asked.get());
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
