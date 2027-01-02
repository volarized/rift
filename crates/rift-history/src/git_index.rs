//! The Git index entries a workspace read takes file identities from.
//!
//! Git records each staged file's stat beside the blob id it hashed. A working-tree file
//! whose stat still equals that record, under Git's own comparison and racy rule, holds
//! the blob's bytes, so its identity is the blob id and no byte is read to name it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use gix::bstr::ByteSlice as _;
use rift_core::{FileIdentity, FileStat, GitBlobId};

use crate::Repository;

/// The Git index that names the files below one workspace root, located once and shared
/// by every read of that workspace.
///
/// Each [`Self::snapshot`] takes the index Git last wrote. The loaded index is kept while
/// the index file's stat stays put, so a snapshot per build costs one stat of that file;
/// the index is read again only after Git wrote it. Its trailing checksum is not verified,
/// so reading it hashes nothing.
#[derive(Debug)]
pub struct GitIndexSource {
    root: PathBuf,
    index_path: PathBuf,
    object_hash: gix::hash::Kind,
    options: gix::index::entry::stat::Options,
    prefix: String,
    loaded: Mutex<Option<(FileStat, Arc<gix::index::File>)>>,
}

impl GitIndexSource {
    /// The Git index of the repository that versions `root`, or nothing for an
    /// unversioned workspace or one whose configuration Git cannot read.
    #[must_use]
    pub fn open(root: &Path) -> Option<Self> {
        let repository = Repository::open(root).ok()?;
        Some(Self {
            root: repository.root().to_path_buf(),
            index_path: repository.inner.index_path(),
            object_hash: repository.inner.object_hash(),
            options: repository.inner.stat_options().ok()?,
            prefix: repository.prefix.clone(),
            loaded: Mutex::new(None),
        })
    }

    /// The index Git last wrote, or nothing when no index file exists or it cannot be
    /// read.
    #[must_use]
    pub fn snapshot(&self) -> Option<GitIndexSnapshot> {
        let stat = FileStat::of(&std::fs::metadata(&self.index_path).ok()?);
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        let index = match loaded.as_ref() {
            Some((held, index)) if *held == stat => Arc::clone(index),
            _ => {
                let index = Arc::new(
                    gix::index::File::at(
                        &self.index_path,
                        self.object_hash,
                        true,
                        gix::index::decode::Options::default(),
                    )
                    .ok()?,
                );
                *loaded = Some((stat, Arc::clone(&index)));
                index
            }
        };
        Some(GitIndexSnapshot {
            root: self.root.clone(),
            index,
            comparison: StatComparison::new(self.options, &stat),
            prefix: self.prefix.clone(),
        })
    }
}

/// How stat records of working-tree files compare with the entries of one Git index file.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StatComparison {
    options: gix::index::entry::stat::Options,
    /// The device that holds the index file; zero where the platform names none.
    device: u64,
}

impl StatComparison {
    /// The comparison under the repository's stat `options`, for the index file whose stat
    /// record is `index`.
    pub(crate) fn new(options: gix::index::entry::stat::Options, index: &FileStat) -> Self {
        #[cfg(unix)]
        let device = index.status.device;
        #[cfg(not(unix))]
        let device = {
            let _ = index;
            0
        };
        Self { options, device }
    }

    /// Whether the file `metadata` describes has the stat record `entry` holds.
    pub(crate) fn matches(
        self,
        entry: &gix::index::Entry,
        metadata: &gix::index::fs::Metadata,
    ) -> bool {
        gix::index::entry::Stat::from_fs(metadata)
            .is_ok_and(|stat| entry.stat.matches(&stat, self.options_for(metadata)))
    }

    /// Whether the file `metadata` describes holds the blob `entry` names: its stat record
    /// matches and is not racy, since its modification time precedes that of `index`.
    pub(crate) fn proves(
        self,
        index: &gix::index::State,
        entry: &gix::index::Entry,
        metadata: &gix::index::fs::Metadata,
    ) -> bool {
        self.matches(entry, metadata)
            && !entry
                .stat
                .is_racy(index.timestamp(), self.options_for(metadata))
    }

    /// As [`Self::proves`], for a file closed to this process. Closing a file moves its change
    /// time, so that time is not compared. Its size and modification time alone prove nothing,
    /// so nothing is proven where Git's `checkStat` asks for no more.
    fn proves_closed(
        self,
        index: &gix::index::State,
        entry: &gix::index::Entry,
        metadata: &gix::index::fs::Metadata,
    ) -> bool {
        let options = gix::index::entry::stat::Options {
            trust_ctime: false,
            ..self.options_for(metadata)
        };
        options.check_stat
            && gix::index::entry::Stat::from_fs(metadata)
                .is_ok_and(|stat| entry.stat.matches(&stat, options))
            && !entry.stat.is_racy(index.timestamp(), options)
    }

    /// Whether the file `entry` of `index` names below `worktree_root` may hold another blob: it
    /// is gone, is no regular file any more, or its stat record does not prove it unchanged. An
    /// entry that is no regular file, or whose file Git does not look at, leaves nothing open.
    pub(crate) fn leaves_open(
        self,
        index: &gix::index::State,
        entry: &gix::index::Entry,
        worktree_root: &Path,
    ) -> bool {
        use gix::index::entry::{Flags, Mode};

        if !matches!(entry.mode, Mode::FILE | Mode::FILE_EXECUTABLE)
            || entry
                .flags
                .intersects(Flags::ASSUME_VALID | Flags::SKIP_WORKTREE)
        {
            return false;
        }
        let Ok(relative) = gix::path::from_bstr(entry.path(index)) else {
            return false;
        };
        let metadata = gix::index::fs::Metadata::from_path_no_follow(&worktree_root.join(relative));
        !metadata.is_ok_and(|metadata| metadata.is_file() && self.proves(index, entry, &metadata))
    }

    /// The repository's options, with nanoseconds for a file on the index file's device: the
    /// two share a clock, so the racy test need not stop at the second. Git's `checkStat`
    /// and `trustctime` settings still govern the match.
    fn options_for(self, metadata: &gix::index::fs::Metadata) -> gix::index::entry::stat::Options {
        let one_clock = cfg!(unix) && self.options.check_stat && metadata.dev() == self.device;
        gix::index::entry::stat::Options {
            use_nsec: self.options.use_nsec || one_clock,
            ..self.options
        }
    }
}

/// One read of the Git index, answering which working-tree files hold the blob their
/// entry names.
#[derive(Clone)]
pub struct GitIndexSnapshot {
    root: PathBuf,
    pub(crate) index: Arc<gix::index::File>,
    comparison: StatComparison,
    prefix: String,
}

impl std::fmt::Debug for GitIndexSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GitIndexSnapshot")
            .field("entries", &self.index.entries().len())
            .finish_non_exhaustive()
    }
}

/// The sparse entry and byte offset of the suffix inside its staged tree.
pub(crate) fn sparse_parent<'a>(
    index: &'a gix::index::State,
    path: &str,
) -> Option<(&'a gix::index::Entry, usize)> {
    if !index.is_sparse() {
        return None;
    }
    path.match_indices('/').find_map(|(position, _)| {
        let entry = index.entry_by_path_and_stage(
            path.as_bytes()[..=position].as_bstr(),
            gix::index::entry::Stage::Unconflicted,
        )?;
        entry.mode.is_sparse().then_some((entry, position + 1))
    })
}

impl GitIndexSnapshot {
    /// Whether Git leaves `path` outside this worktree's sparse checkout.
    ///
    /// Looks up the unconflicted entry and, for a sparse index, its ancestor directories.
    /// An ancestor only covers entries in the staged tree that it names. This says
    /// nothing about a file present on disk, which is still compared normally.
    #[must_use]
    pub fn skips_worktree(&self, path: &str) -> bool {
        self.skips_worktree_in(path, &std::cell::OnceCell::new())
    }

    /// Shares the object store across lookups of missing files in a comparison.
    #[must_use]
    pub fn skips_worktree_in(
        &self,
        path: &str,
        repository: &std::cell::OnceCell<Option<Repository>>,
    ) -> bool {
        use gix::index::entry::{Flags, Stage};

        let path = self.repository_path(path);
        if let Some(entry) = self
            .index
            .entry_by_path_and_stage(path.as_bytes().as_bstr(), Stage::Unconflicted)
        {
            return entry.flags.contains(Flags::SKIP_WORKTREE);
        }
        let Some((entry, start)) = sparse_parent(&self.index, &path) else {
            return false;
        };
        if !entry.flags.contains(Flags::SKIP_WORKTREE) {
            return false;
        }
        let Some(repository) = repository.get_or_init(|| Repository::open(&self.root).ok()) else {
            return false;
        };
        repository
            .inner
            .find_tree(entry.id)
            .ok()
            .and_then(|tree| {
                tree.lookup_entry(path[start..].split('/').map(str::as_bytes))
                    .ok()
                    .flatten()
            })
            .is_some_and(|entry| !entry.mode().is_tree())
    }

    fn repository_path(&self, path: &str) -> String {
        if self.prefix.is_empty() {
            path.to_owned()
        } else {
            format!("{}/{path}", self.prefix)
        }
    }

    /// The blob identity of the workspace file at `path`, open as `file`, or nothing when
    /// its stat cannot prove it holds the staged blob.
    ///
    /// The file holds the blob when its unconflicted entry is a regular file Git checks
    /// (neither assumed valid, skipped in the worktree, nor only intended to add), its
    /// working-tree stat matches the entry under the repository's stat options, its
    /// executable bit matches the entry's mode, and the entry is not racy: its
    /// modification time precedes the index file's.
    #[must_use]
    pub fn blob(&self, path: &str, file: &std::fs::File) -> Option<FileIdentity> {
        self.blob_of(path, &gix::index::fs::Metadata::from_file(file).ok()?)
    }

    /// As [`Self::blob`], for the workspace file at `path` found at `file`, which is not opened.
    #[must_use]
    pub fn blob_at(&self, path: &str, file: &Path) -> Option<FileIdentity> {
        let metadata = gix::index::fs::Metadata::from_path_no_follow(file).ok()?;
        self.blob_of(path, &metadata)
    }

    fn blob_of(&self, path: &str, metadata: &gix::index::fs::Metadata) -> Option<FileIdentity> {
        let (entry, executable) = self.checked_entry(path)?;
        if !metadata.is_file() || (cfg!(unix) && metadata.is_executable() != executable) {
            return None;
        }
        if !self.comparison.proves(&self.index, entry, metadata) {
            return None;
        }
        blob_identity(entry, metadata.len())
    }

    /// As [`Self::blob`], for the workspace file at `path` that this process cannot open, found
    /// at `file`. Its size, modification time, inode and owner are compared; its permissions and
    /// its change time are not, since closing the file moved them.
    #[must_use]
    pub fn closed_blob(&self, path: &str, file: &Path) -> Option<FileIdentity> {
        let (entry, _) = self.checked_entry(path)?;
        let metadata = gix::index::fs::Metadata::from_path_no_follow(file).ok()?;
        if !metadata.is_file() || !self.comparison.proves_closed(&self.index, entry, &metadata) {
            return None;
        }
        blob_identity(entry, metadata.len())
    }

    /// Whether the workspace file at `path`, found at `file`, has another length than when Git
    /// recorded that it holds `blob`. Git calls such a file modified without a look at its bytes.
    #[must_use]
    pub fn is_resized(&self, path: &str, blob: GitBlobId, file: &Path) -> bool {
        let Some((entry, _)) = self.checked_entry(path) else {
            return false;
        };
        let stat = gix::index::fs::Metadata::from_path_no_follow(file)
            .ok()
            .and_then(|metadata| gix::index::entry::Stat::from_fs(&metadata).ok());
        // Git records no length for a file that it cannot tell from an edited one.
        entry.stat.size != 0
            && entry.id.as_bytes() == blob.as_bytes().as_slice()
            && stat.is_some_and(|stat| stat.size != entry.stat.size)
    }

    /// The files that the index names below the workspace folder `folder`, also one with a
    /// conflict or only intended to add, as Git spells them. One that Git does not check out is
    /// left out.
    pub fn files_below(&self, folder: &str) -> impl Iterator<Item = &str> {
        use gix::index::entry::{Flags, Mode};

        let (inside, prefix) = if self.prefix.is_empty() {
            (0, format!("{folder}/"))
        } else {
            let below = format!("{}/{folder}/", self.prefix);
            (self.prefix.len() + 1, below)
        };
        let entries = self.index.prefixed_entries(prefix.as_bytes().as_bstr());
        let files = entries.unwrap_or_default().iter().filter(|entry| {
            matches!(entry.mode, Mode::FILE | Mode::FILE_EXECUTABLE)
                && !entry.flags.contains(Flags::SKIP_WORKTREE)
        });
        files.filter_map(move |entry| {
            let path = std::str::from_utf8(entry.path(&self.index)).ok()?;
            path.get(inside..)
        })
    }

    /// The unconflicted entry Git checks at the workspace path `path`, and whether its
    /// mode is executable: a regular file neither assumed valid, skipped in the worktree,
    /// nor only intended to add.
    fn checked_entry(&self, path: &str) -> Option<(&gix::index::Entry, bool)> {
        use gix::index::entry::{Flags, Mode, Stage};

        let repository_path = self.repository_path(path);
        let entry = self
            .index
            .entry_by_path(repository_path.as_bytes().as_bstr())?;
        if entry.flags.stage() != Stage::Unconflicted
            || entry
                .flags
                .intersects(Flags::ASSUME_VALID | Flags::SKIP_WORKTREE | Flags::INTENT_TO_ADD)
        {
            return None;
        }
        let executable = match entry.mode {
            Mode::FILE => false,
            Mode::FILE_EXECUTABLE => true,
            _ => return None,
        };
        Some((entry, executable))
    }
}

/// The identity of the blob `entry` stages, for a working-tree file of `length` bytes.
fn blob_identity(entry: &gix::index::Entry, length: u64) -> Option<FileIdentity> {
    let id = <[u8; 20]>::try_from(entry.id.as_bytes()).ok()?;
    Some(FileIdentity::Blob {
        id: GitBlobId::from_bytes(id),
        length,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, SystemTime};

    use rift_core::FileIdentity;

    use super::GitIndexSource;
    use crate::fixture;

    /// Writes `path` with `bytes` and moves its modification time a minute back, so the
    /// index Git writes after it is never in the same second.
    fn write_settled(root: &std::path::Path, path: &str, bytes: &[u8]) {
        let absolute = root.join(path);
        fs::write(&absolute, bytes).expect("fixture file");
        fs::File::options()
            .write(true)
            .open(&absolute)
            .expect("fixture handle")
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .expect("settle the modification time");
    }

    #[test]
    fn a_clean_tracked_file_names_the_blob_git_hashed() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fixture::init(root);
        write_settled(root, "lib.rs", b"pub fn beacon() {}\n");
        fixture::commit_all(root, "initial");
        let source = GitIndexSource::open(root).expect("a versioned workspace");
        let snapshot = source.snapshot().expect("index snapshot");
        let file = fs::File::open(root.join("lib.rs")).expect("open");
        let Some(FileIdentity::Blob { id, length }) = snapshot.blob("lib.rs", &file) else {
            panic!("a clean tracked file names its blob");
        };
        assert_eq!(id.to_string(), fixture::hash_object(root, "lib.rs"));
        assert_eq!(length, 19);
    }

    #[test]
    fn a_modified_racy_or_untracked_file_names_no_blob() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fixture::init(root);
        write_settled(root, "edited.rs", b"pub fn edited() {}\n");
        fs::write(root.join("racy.rs"), b"pub fn racy() {}\n").expect("racy file");
        fs::File::options()
            .write(true)
            .open(root.join("racy.rs"))
            .expect("racy handle")
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .expect("a modification time after the index file's");
        fixture::commit_all(root, "initial");
        fs::write(root.join("edited.rs"), b"pub fn edited() -> u8 { 1 }\n").expect("edit");
        write_settled(root, "untracked.rs", b"pub fn untracked() {}\n");
        let snapshot = GitIndexSource::open(root)
            .expect("a versioned workspace")
            .snapshot()
            .expect("index snapshot");
        for path in ["edited.rs", "racy.rs", "untracked.rs"] {
            let file = fs::File::open(root.join(path)).expect("open");
            assert_eq!(snapshot.blob(path, &file), None, "{path} names no blob");
        }
    }

    /// Closing a file moves its change time and nothing else that is compared.
    #[cfg(unix)]
    #[test]
    fn a_closed_file_names_its_blob_by_what_closing_leaves() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fixture::init(root);
        for path in ["kept.rs", "edited.rs", "young.rs"] {
            write_settled(root, path, b"pub fn beacon() {}\n");
        }
        fs::File::options()
            .write(true)
            .open(root.join("young.rs"))
            .expect("fixture handle")
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .expect("a modification time after the index file's");
        fixture::commit_all(root, "initial");
        let blob = fixture::hash_object(root, "kept.rs");
        fs::write(root.join("edited.rs"), b"pub fn BEACON() {}\n").expect("edit");
        for path in ["kept.rs", "edited.rs", "young.rs"] {
            let closed = fs::Permissions::from_mode(0o000);
            fs::set_permissions(root.join(path), closed).expect("close file");
        }
        let named = |path: &str| {
            let source = GitIndexSource::open(root).expect("a versioned workspace");
            let snapshot = source.snapshot().expect("index snapshot");
            match snapshot.closed_blob(path, &root.join(path)) {
                Some(FileIdentity::Blob { id, .. }) => Some(id.to_string()),
                _ => None,
            }
        };
        assert_eq!(named("kept.rs"), Some(blob));
        assert_eq!(named("edited.rs"), None);
        assert_eq!(named("young.rs"), None, "as young as the index");
        fixture::git(root, &["config", "core.checkStat", "minimal"]);
        assert_eq!(named("kept.rs"), None, "size and time alone");
    }

    #[test]
    fn a_resized_file_is_told_by_the_length_git_recorded() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fixture::init(root);
        write_settled(root, "image.bin", b"\0one");
        fixture::commit_all(root, "initial");
        let snapshot = GitIndexSource::open(root)
            .and_then(|source| source.snapshot())
            .expect("index snapshot");
        let file = root.join("image.bin");
        let opened = fs::File::open(&file).expect("open");
        let Some(FileIdentity::Blob { id: blob, .. }) = snapshot.blob("image.bin", &opened) else {
            panic!("a clean tracked file names its blob");
        };
        let other = rift_core::GitBlobId::from_bytes([7; 20]);
        for (bytes, is_resized) in [(b"\0two".as_slice(), false), (b"\0three", true)] {
            fs::write(&file, bytes).expect("edit");
            assert_eq!(snapshot.is_resized("image.bin", blob, &file), is_resized);
            assert!(!snapshot.is_resized("image.bin", other, &file));
        }
    }

    #[test]
    fn a_workspace_below_the_repository_root_names_blobs_under_its_prefix() {
        let directory = tempfile::tempdir().expect("repository");
        let repository = directory.path();
        fixture::init(repository);
        fs::create_dir(repository.join("crate")).expect("workspace directory");
        write_settled(repository, "crate/lib.rs", b"pub fn nested() {}\n");
        fixture::commit_all(repository, "initial");
        let snapshot = GitIndexSource::open(&repository.join("crate"))
            .expect("a versioned workspace")
            .snapshot()
            .expect("index snapshot");
        let file = fs::File::open(repository.join("crate/lib.rs")).expect("open");
        assert!(matches!(
            snapshot.blob("lib.rs", &file),
            Some(FileIdentity::Blob { .. })
        ));
    }

    #[test]
    fn the_files_below_a_folder_are_those_of_that_folder_in_the_workspace() {
        let directory = tempfile::tempdir().expect("repository");
        let repository = directory.path();
        fixture::init(repository);
        for path in [
            "pkg/outside.rs",
            "crate/pkg/lib.rs",
            "crate/pkg/deep/more.rs",
            "crate/pkg.rs",
            "crate/pkgs/other.rs",
        ] {
            let absolute = repository.join(path);
            fs::create_dir_all(absolute.parent().expect("a folder")).expect("fixture folder");
            fs::write(absolute, b"pub fn beacon() {}\n").expect("fixture file");
        }
        fixture::git(repository, &["add", "--all"]);
        let below = |root: &std::path::Path, folder: &str| {
            let source = GitIndexSource::open(root).expect("a versioned workspace");
            let snapshot = source.snapshot().expect("index snapshot");
            let files = snapshot.files_below(folder).map(str::to_owned);
            files.collect::<Vec<_>>()
        };
        let workspace = repository.join("crate");
        assert_eq!(below(&workspace, "pkg"), ["pkg/deep/more.rs", "pkg/lib.rs"]);
        assert_eq!(below(repository, "pkg"), ["pkg/outside.rs"]);
        assert!(below(&workspace, "absent").is_empty());
    }

    #[test]
    fn an_unversioned_workspace_has_no_git_index() {
        let directory = tempfile::tempdir().expect("workspace");
        assert!(GitIndexSource::open(directory.path()).is_none());
    }
}
