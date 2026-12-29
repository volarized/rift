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

impl GitIndexSnapshot {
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
        let (entry, executable) = self.checked_entry(path)?;
        let metadata = gix::index::fs::Metadata::from_file(file).ok()?;
        if !metadata.is_file() || (cfg!(unix) && metadata.is_executable() != executable) {
            return None;
        }
        if !self.comparison.proves(&self.index, entry, &metadata) {
            return None;
        }
        blob_identity(entry, metadata.len())
    }

    /// The unconflicted entry Git checks at the workspace path `path`, and whether its
    /// mode is executable: a regular file neither assumed valid, skipped in the worktree,
    /// nor only intended to add.
    fn checked_entry(&self, path: &str) -> Option<(&gix::index::Entry, bool)> {
        use gix::index::entry::{Flags, Mode, Stage};

        let repository_path = if self.prefix.is_empty() {
            path.to_owned()
        } else {
            format!("{}/{path}", self.prefix)
        };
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
    fn an_unversioned_workspace_has_no_git_index() {
        let directory = tempfile::tempdir().expect("workspace");
        assert!(GitIndexSource::open(directory.path()).is_none());
    }
}
