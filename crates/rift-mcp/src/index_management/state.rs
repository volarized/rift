//! Index sync status and counts reported by the operator command.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_error::{RiftError, errors};
use rift_history::Repository;
use rift_index::DatabaseName;
use rift_protocol::identity::SymbolNamespace;

use super::{IndexCounts, history, unavailable};

const SYNC_LOCK: &str = "index-sync.lock";
const SYNC_LOG: &str = "index-sync.log";
const COUNTS_FILE: &str = "index-counts.json";
const COUNTS_BYTES_MAX: u64 = 512;

/// Size and last indexed publication of each served project folder.
#[derive(Debug)]
pub struct IndexInfo {
    /// Index receipts, state sizes and sync status for each project folder.
    pub workspaces: Vec<WorkspaceIndexInfo>,
    /// Bytes in the shared repository indexes, each counted once for all its worktrees.
    pub shared_index_bytes: u64,
}

/// The persisted index and status of one project folder.
#[derive(Debug)]
pub struct WorkspaceIndexInfo {
    /// Project folder that holds this index.
    pub root: PathBuf,
    /// Bytes of every file in its state folder: databases, their logs, and stores.
    pub bytes: u64,
    /// The last indexed publication for this workspace, when available.
    pub counts: Option<IndexCounts>,
    /// Whether an explicit sync holds the workspace's sync lock.
    pub syncing: bool,
}

/// Most entries one walk of a state folder reads.
const STATE_WALK_ENTRIES_MAX: usize = 1_000_000;

/// The folder below a state folder holding the worktrees Rift checks out: source, not state.
const WORKTREES_FOLDER: &str = "worktrees";

/// Reads sizes and published counts of the repository at `root` and its worktrees, without
/// starting the server or creating state.
///
/// # Errors
/// Reports unreadable workspace state or registered Git worktree storage.
pub fn info(root: &Path) -> Result<IndexInfo, RiftError> {
    let mut output = IndexInfo {
        workspaces: Vec::new(),
        shared_index_bytes: 0,
    };
    let mut shared = Vec::new();
    project(root, &mut output, &mut shared)?;
    Ok(output)
}

/// Reads [`info`] for every project folder a proxy started at `root` serves: the
/// repository at `root` and its worktrees, its profiles, each extra project, and each extra
/// project's worktrees and profiles. A shared repository index several of them use is counted once.
///
/// # Errors
/// Reports a configuration the proxy refuses, or unreadable workspace state.
pub fn served_info(root: &Path, home: Option<&Path>) -> Result<IndexInfo, RiftError> {
    let mut output = IndexInfo {
        workspaces: Vec::new(),
        shared_index_bytes: 0,
    };
    let mut shared = Vec::new();
    project(root, &mut output, &mut shared)?;
    for served in crate::proxy::served_roots(root, home)? {
        if output
            .workspaces
            .iter()
            .all(|workspace| workspace.root != served)
        {
            project(&served, &mut output, &mut shared)?;
        }
    }
    Ok(output)
}

/// Appends the rows of the project at `root` and its linked worktrees,
/// and adds its repository's shared index unless `shared` already holds it.
fn project(
    root: &Path,
    output: &mut IndexInfo,
    shared: &mut Vec<PathBuf>,
) -> Result<(), RiftError> {
    let root = root.canonicalize().map_err(|error| disk(root, error))?;
    let repository = match Repository::open(&root) {
        Ok(repository) => Some(repository),
        Err(error) if error.slug() == errors::history::unversioned::SLUG => None,
        Err(error) => return Err(error),
    };
    let roots = match repository.as_ref() {
        Some(repo) => history::workspace_roots(repo, true)?,
        _ => vec![root],
    };
    let shared_directory = repository
        .as_ref()
        .map(|repository| repository.common_directory().join(RIFT_STATE_DIRECTORY));
    let shared_ready = shared_directory
        .as_deref()
        .map(|directory| regular_file(&DatabaseName::Index.path(directory)))
        .transpose()?
        .unwrap_or(false);
    if let Some(directory) = shared_directory
        && !shared.contains(&directory)
    {
        output.shared_index_bytes = output
            .shared_index_bytes
            .saturating_add(state_bytes(&directory)?);
        shared.push(directory);
    }
    for root in roots {
        if output
            .workspaces
            .iter()
            .any(|workspace| workspace.root == root)
        {
            continue;
        }
        let directory = state_directory(&root)?;
        let local_ready = !shared_ready && regular_file(&DatabaseName::Index.path(&directory))?;
        output.workspaces.push(WorkspaceIndexInfo {
            bytes: state_bytes(&directory)?,
            counts: if shared_ready || local_ready {
                read_counts(&directory)?
            } else {
                None
            },
            syncing: sync_running(&directory)?,
            root,
        });
    }
    Ok(())
}

/// The bytes of every regular file below the state folder `directory`, past the worktrees
/// Rift checks out there; zero when the folder does not exist.
fn state_bytes(directory: &Path) -> Result<u64, RiftError> {
    let mut total = 0_u64;
    let mut pending = vec![directory.to_path_buf()];
    let mut read = 0_usize;
    while let Some(current) = pending.pop() {
        let entries = match std::fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(disk(&current, error)),
        };
        for entry in entries {
            let entry = entry.map_err(|error| disk(&current, error))?;
            read += 1;
            if read > STATE_WALK_ENTRIES_MAX {
                return Err(disk(
                    directory,
                    io::Error::other("state folder exceeds its walk bound"),
                ));
            }
            let path = entry.path();
            let data = entry.metadata().map_err(|error| disk(&path, error))?;
            if data.is_dir() {
                if !(current == directory && entry.file_name() == WORKTREES_FOLDER) {
                    pending.push(path);
                }
            } else if data.is_file() {
                total = total.saturating_add(data.len());
            }
        }
    }
    Ok(total)
}

pub(super) fn state_directory(root: &Path) -> Result<PathBuf, RiftError> {
    let directory = crate::workspace_state_directory(root, &SymbolNamespace::Local)?;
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

pub(crate) struct SyncLock {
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
