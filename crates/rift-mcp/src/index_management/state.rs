//! Index sync status and counts reported by the operator command.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rift_core::constants::WRITE_AHEAD_LOG_SUFFIX;
use rift_error::{RiftError, errors};
use rift_history::Repository;
use rift_history_store::StoreLocation;
use rift_index::DatabaseName;
use rift_protocol::identity::SymbolOwner;

use super::{IndexCounts, history, unavailable};
use crate::validation::ConfigurationState;

const SYNC_LOCK: &str = "index-sync.lock";
const SYNC_LOG: &str = "index-sync.log";
const COUNTS_FILE: &str = "index-counts.json";
const COUNTS_BYTES_MAX: u64 = 512;

/// Size and last indexed publication of each workspace in the repository.
#[derive(Debug)]
pub struct IndexInfo {
    /// Index receipts, database sizes and sync status for each worktree.
    pub workspaces: Vec<WorkspaceIndexInfo>,
    /// Bytes in the repository's shared history databases, counted once each.
    pub shared_history_bytes: u64,
}

/// The persisted index and status of one worktree.
#[derive(Debug)]
pub struct WorkspaceIndexInfo {
    /// Workspace root that holds this index.
    pub root: PathBuf,
    /// Bytes in its index, vectors and worktree history files.
    pub bytes: u64,
    /// The last indexed publication for this workspace, when available.
    pub counts: Option<IndexCounts>,
    /// Whether an explicit sync holds the workspace's sync lock.
    pub syncing: bool,
}

/// Reads sizes and published counts without starting the server or creating state.
///
/// # Errors
/// Reports unreadable workspace state or registered Git worktree storage.
pub fn info(root: &Path) -> Result<IndexInfo, RiftError> {
    let root = root.canonicalize().map_err(|error| disk(root, error))?;
    let repository = match Repository::open(&root) {
        Ok(repository) => Some(repository),
        Err(error) if error.slug() == errors::history::unversioned::SLUG => None,
        Err(error) => return Err(error),
    };
    let roots = repository.as_ref().map_or_else(
        || Ok(vec![root]),
        |repo| history::workspace_roots(repo, true),
    )?;
    let mut shared = BTreeSet::new();
    let mut output = IndexInfo {
        workspaces: Vec::with_capacity(roots.len()),
        shared_history_bytes: 0,
    };
    for root in roots {
        let directory = state_directory(&root)?;
        let configuration = ConfigurationState::accept(&root);
        let revision = history::store_revision(&configuration);
        if let Some(repository) = &repository {
            let location = StoreLocation::new(repository.common_directory(), &revision);
            ensure_directory(location.folder())?;
            let database = location.database();
            if shared.insert(database.clone()) {
                output.shared_history_bytes = output
                    .shared_history_bytes
                    .saturating_add(database_bytes(&database)?);
            }
        }
        let index = DatabaseName::Index.path(&directory);
        let vectors = DatabaseName::Vectors.path(&directory);
        let history = StoreLocation::in_worktree_state(&directory, &revision);
        let bytes = database_bytes(&index)?
            .saturating_add(database_bytes(&vectors)?)
            .saturating_add(database_bytes(&history.database())?);
        output.workspaces.push(WorkspaceIndexInfo {
            root,
            bytes,
            counts: if regular_file(&index)? {
                read_counts(&directory)?
            } else {
                None
            },
            syncing: sync_running(&directory)?,
        });
    }
    Ok(output)
}

pub(super) fn state_directory(root: &Path) -> Result<PathBuf, RiftError> {
    let directory = crate::workspace_state_directory(root, &SymbolOwner::Local)?;
    ensure_directory(&directory)?;
    Ok(directory)
}

pub(super) fn ensure_directory(path: &Path) -> Result<(), RiftError> {
    match path.symlink_metadata() {
        Ok(data) if data.is_dir() => Ok(()),
        Ok(_) => Err(disk(path, io::Error::other("expected a regular directory"))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(disk(path, error)),
    }
}

pub(super) fn regular_file(path: &Path) -> Result<bool, RiftError> {
    file_bytes(path).map(|bytes| bytes.is_some())
}

fn file_bytes(path: &Path) -> Result<Option<u64>, RiftError> {
    match path.symlink_metadata() {
        Ok(data) if data.is_file() => Ok(Some(data.len())),
        Ok(_) => Err(disk(path, io::Error::other("expected a regular file"))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(disk(path, error)),
    }
}

fn database_bytes(database: &Path) -> Result<u64, RiftError> {
    ["", WRITE_AHEAD_LOG_SUFFIX, "-shm"]
        .into_iter()
        .try_fold(0_u64, |total, suffix| {
            let mut name = database.as_os_str().to_owned();
            name.push(suffix);
            Ok(total.saturating_add(file_bytes(Path::new(&name))?.unwrap_or_default()))
        })
}

fn read_counts(directory: &Path) -> Result<Option<IndexCounts>, RiftError> {
    let path = directory.join(COUNTS_FILE);
    let Some(bytes) = file_bytes(&path)? else {
        return Ok(None);
    };
    if bytes > COUNTS_BYTES_MAX {
        return Err(disk(
            &path,
            io::Error::other("index counts exceed their size bound"),
        ));
    }
    let file = File::open(&path).map_err(|error| disk(&path, error))?;
    serde_json::from_reader(file.take(COUNTS_BYTES_MAX))
        .map(Some)
        .map_err(|error| disk(&path, io::Error::other(error)))
}

pub(crate) fn write_counts(directory: &Path, counts: &IndexCounts) -> Result<(), RiftError> {
    let path = directory.join(COUNTS_FILE);
    let mut file =
        tempfile::NamedTempFile::new_in(directory).map_err(|error| disk(&path, error))?;
    serde_json::to_writer(&mut file, counts)
        .map_err(|error| disk(&path, io::Error::other(error)))?;
    file.flush().map_err(|error| disk(&path, error))?;
    file.persist(&path)
        .map_err(|error| disk(&path, error.error))?;
    Ok(())
}

pub(super) struct SyncLock {
    _file: File,
}

impl SyncLock {
    pub(super) fn claim(directory: &Path) -> Result<Self, RiftError> {
        std::fs::create_dir_all(directory).map_err(|error| disk(directory, error))?;
        let path = directory.join(SYNC_LOCK);
        regular_file(&path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| disk(&path, error))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(unavailable("sync index", "another index sync is running"))
            }
            Err(std::fs::TryLockError::Error(error)) => Err(disk(&path, error)),
        }
    }
}

pub(super) fn sync_running(directory: &Path) -> Result<bool, RiftError> {
    let path = directory.join(SYNC_LOCK);
    if !regular_file(&path)? {
        return Ok(false);
    }
    let file = File::open(&path).map_err(|error| disk(&path, error))?;
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(disk(&path, error)),
    }
}

pub(super) fn spawn(
    root: &Path,
    directory: &Path,
    mode: &'static str,
    max_revisions: u64,
) -> Result<u32, RiftError> {
    std::fs::create_dir_all(directory).map_err(|error| disk(directory, error))?;
    let path = directory.join(SYNC_LOG);
    regular_file(&path)?;
    let log = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .map_err(|error| disk(&path, error))?;
    crate::spawn::spawn_detached_index(root, mode, max_revisions, log)
        .map_err(|error| disk(&path, error))
}

fn disk(path: &Path, error: io::Error) -> RiftError {
    errors::index::workspace_filesystem()
        .path(path)
        .source(error)
        .error()
}
