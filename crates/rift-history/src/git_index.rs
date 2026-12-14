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
            options: self.options,
            prefix: self.prefix.clone(),
            #[cfg(unix)]
            device: stat.status.device,
        })
    }
}

/// One read of the Git index, answering which working-tree files hold the blob their
/// entry names.
#[derive(Clone)]
pub struct GitIndexSnapshot {
    #[cfg(unix)]
    device: u64,
    index: Arc<gix::index::File>,
    options: gix::index::entry::stat::Options,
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
        use gix::index::entry::Stat;

        let (entry, executable) = self.checked_entry(path)?;
        let metadata = gix::index::fs::Metadata::from_file(file).ok()?;
        if !metadata.is_file() || (cfg!(unix) && metadata.is_executable() != executable) {
            return None;
        }
        let stat = Stat::from_fs(&metadata).ok()?;
        let mut options = self.options;
        #[cfg(unix)]
        if options.check_stat && metadata.dev() == self.device {
            // File and index share a clock: retain nanoseconds for the racy test.
            // Git's checkStat and trustctime policy still governs stat matching.
            options.use_nsec = true;
        }
        if !entry.stat.matches(&stat, options)
            || entry.stat.is_racy(self.index.timestamp(), options)
        {
            return None;
        }
        blob_identity(entry, metadata.len())
    }

    /// The blob identity of `bytes`, just read from the workspace file at `path`, when
    /// they are the bytes its entry stages: Git's racy-clean comparison, for a file whose
    /// stat cannot prove it.
    ///
    /// A racy entry, a checkout that rewrote the file with the same bytes, and a changed
    /// executable bit all leave the stat unable to prove the blob while the bytes still
    /// hold it. Git hashes such a file to tell, and so does this: only when the length
    /// equals the one the entry records, so a file of another length is never hashed. The
    /// key names the bytes alone; the executable bit is recorded beside it.
    #[must_use]
    pub fn blob_of_content(&self, path: &str, bytes: &[u8]) -> Option<FileIdentity> {
        let (entry, _) = self.checked_entry(path)?;
        let length = u64::try_from(bytes.len()).ok()?;
        if u64::from(entry.stat.size) != length & u64::from(u32::MAX) {
            return None;
        }
        let hashed = gix::objs::compute_hash(entry.id.kind(), gix::objs::Kind::Blob, bytes).ok()?;
        (hashed == entry.id)
            .then(|| blob_identity(entry, length))
            .flatten()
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
    fn the_bytes_of_a_racy_or_touched_file_name_the_blob_they_hold() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fixture::init(root);
        for path in ["racy.rs", "edited.rs", "grown.rs"] {
            write_settled(root, path, b"pub fn kept() {}\n");
        }
        fixture::commit_all(root, "initial");
        fs::File::options()
            .write(true)
            .open(root.join("racy.rs"))
            .expect("racy handle")
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .expect("a modification time after the index file's");
        fs::write(root.join("edited.rs"), b"pub fn kept() {}\r").expect("same length");
        fs::write(root.join("grown.rs"), b"pub fn kept() {}\n\n").expect("grown");
        write_settled(root, "untracked.rs", b"pub fn kept() {}\n");
        let snapshot = GitIndexSource::open(root)
            .expect("a versioned workspace")
            .snapshot()
            .expect("index snapshot");
        let racy = fs::File::open(root.join("racy.rs")).expect("open");
        assert_eq!(snapshot.blob("racy.rs", &racy), None, "no stat proves it");
        let Some(FileIdentity::Blob { id, length }) =
            snapshot.blob_of_content("racy.rs", b"pub fn kept() {}\n")
        else {
            panic!("the staged bytes name their blob");
        };
        assert_eq!(id.to_string(), fixture::hash_object(root, "racy.rs"));
        assert_eq!(length, 17);
        for (path, bytes) in [
            ("edited.rs", &b"pub fn kept() {}\r"[..]),
            ("grown.rs", &b"pub fn kept() {}\n\n"[..]),
            ("untracked.rs", &b"pub fn kept() {}\n"[..]),
        ] {
            assert_eq!(
                snapshot.blob_of_content(path, bytes),
                None,
                "{path} holds no staged blob"
            );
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
