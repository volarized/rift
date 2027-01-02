//! Index sync status and counts reported by the operator command.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::storage::WorkspaceIdentity;
use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_error::{RiftError, errors};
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
}

impl IndexInfo {
    /// Bytes in the shared repository indexes, each counted once for all its project folders.
    #[must_use]
    pub fn shared_index_bytes(&self) -> u64 {
        let shared = self
            .workspaces
            .iter()
            .filter_map(|workspace| workspace.shared_index.as_ref());
        SharedIndex::total_bytes(shared)
    }
}

/// The index one Git repository keeps for all its worktrees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedIndex {
    /// The state folder in the repository's common Git directory.
    pub directory: PathBuf,
    /// Bytes of every file in that folder.
    pub bytes: u64,
}

impl SharedIndex {
    /// The summed bytes of `indexes`, one that several project folders read counted once.
    #[must_use]
    pub fn total_bytes<'a>(indexes: impl IntoIterator<Item = &'a Self>) -> u64 {
        let distinct: BTreeMap<_, _> = indexes
            .into_iter()
            .map(|index| (index.directory.as_path(), index.bytes))
            .collect();
        distinct.into_values().fold(0, u64::saturating_add)
    }
}

/// The persisted index and status of one project folder.
#[derive(Debug)]
pub struct WorkspaceIndexInfo {
    /// Project folder that holds this index.
    pub root: PathBuf,
    /// Bytes of every file in its state folder: databases, their logs, and stores.
    pub bytes: u64,
    /// The shared repository index this project folder reads, when Git tracks it.
    pub shared_index: Option<SharedIndex>,
    /// The last indexed publication for this workspace, when available.
    pub counts: Option<IndexCounts>,
    /// Whether an explicit sync holds the workspace's sync lock.
    pub syncing: bool,
    /// The registration name of a project or profile the current project serves.
    pub name: Option<String>,
    /// The project or profile kind identified by its accepted registration.
    pub namespace: SymbolNamespace,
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
    };
    project(root, &mut output)?;
    Ok(output)
}

/// Reads [`info`] for every project folder a proxy started at `root` serves: the
/// repository at `root` and its worktrees, its profiles, each registered project, and
/// each registered project's worktrees and profiles. A shared repository index several
/// of them use is counted once.
///
/// # Errors
/// Reports a configuration the proxy refuses, or unreadable workspace state.
pub fn served_info(root: &Path, home: Option<&Path>) -> Result<IndexInfo, RiftError> {
    let mut output = IndexInfo {
        workspaces: Vec::new(),
    };
    project(root, &mut output)?;
    let mut served: Vec<_> = crate::proxy::served_indexes(root, home)?
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    served.sort();
    for served in served {
        if output
            .workspaces
            .iter()
            .all(|workspace| workspace.root != served)
        {
            project(&served, &mut output)?;
        }
    }
    Ok(output)
}

/// Reads the project folder at `root`, then each project it serves by registration name:
/// its profiles, each registered project, and each registered project's profiles.
/// Worktrees and other indexes stay out.
///
/// # Errors
/// Reports a configuration the proxy refuses, or unreadable workspace state.
pub fn current_info(root: &Path, home: Option<&Path>) -> Result<IndexInfo, RiftError> {
    let mut workspaces = vec![workspace(root, None, &[])?];
    for (name, path) in crate::proxy::served_projects(root, home)? {
        workspaces.push(workspace(&path, Some(name), &workspaces)?);
    }
    Ok(IndexInfo { workspaces })
}

/// The row of the one project folder at `root`, beside the rows already `read`.
fn workspace(
    root: &Path,
    name: Option<String>,
    read: &[WorkspaceIndexInfo],
) -> Result<WorkspaceIndexInfo, RiftError> {
    let root = root.canonicalize().map_err(|error| disk(root, error))?;
    let identity = WorkspaceIdentity::open(&root)?;
    let common = identity
        .repository
        .as_ref()
        .map(|repo| repo.common_directory());
    let shared_ready = shared_index_ready(common)?;
    let shared_index = shared_index(common, read)?;
    workspace_row(root, &identity.state, (shared_index, shared_ready), name)
}

/// The shared index under `common`, measured once for all the rows already `read`.
fn shared_index(
    common: Option<&Path>,
    read: &[WorkspaceIndexInfo],
) -> Result<Option<SharedIndex>, RiftError> {
    let Some(common) = common else {
        return Ok(None);
    };
    let directory = common.join(RIFT_STATE_DIRECTORY);
    let known = read
        .iter()
        .filter_map(|workspace| workspace.shared_index.as_ref())
        .find(|index| index.directory == directory);
    if let Some(index) = known {
        return Ok(Some(index.clone()));
    }
    let bytes = state_bytes(&directory)?;
    Ok(Some(SharedIndex { directory, bytes }))
}

/// Whether the shared repository index under `common` holds an index database.
fn shared_index_ready(common: Option<&Path>) -> Result<bool, RiftError> {
    common
        .map(|common| regular_file(&DatabaseName::Index.path(&common.join(RIFT_STATE_DIRECTORY))))
        .transpose()
        .map(|ready| ready.unwrap_or(false))
}

/// One project folder's row, reading counts when an index database is ready.
fn workspace_row(
    root: PathBuf,
    directory: &Path,
    (shared_index, shared_ready): (Option<SharedIndex>, bool),
    name: Option<String>,
) -> Result<WorkspaceIndexInfo, RiftError> {
    ensure_directory(directory)?;
    let _lease = rift_index::repository_generation::lease_linked_store(directory, false)
        .map_err(|error| disk(directory, error))?;
    let counts = if shared_ready || regular_file(&DatabaseName::Index.path(directory))? {
        read_counts(directory)?
    } else {
        None
    };
    let bytes = state_bytes(directory)?;
    let syncing = sync_running(directory)?;
    Ok(WorkspaceIndexInfo {
        bytes,
        shared_index,
        counts,
        syncing,
        root,
        namespace: name
            .as_deref()
            .and_then(crate::proxy::backend_owner)
            .unwrap_or(SymbolNamespace::Local),
        name,
    })
}

/// Appends the rows of the project at `root` and its linked worktrees.
fn project(root: &Path, output: &mut IndexInfo) -> Result<(), RiftError> {
    let root = root.canonicalize().map_err(|error| disk(root, error))?;
    project_rows(&root, output, |_| {})
}

fn project_rows(
    root: &Path,
    output: &mut IndexInfo,
    after_listing: impl Fn(&Path),
) -> Result<(), RiftError> {
    let repository = rift_history::Repository::discover_for_storage(root)?;
    let common = repository
        .as_ref()
        .map(rift_history::Repository::common_directory);
    let roots = match &repository {
        Some(repo) => history::workspace_roots(repo)?,
        None => vec![(root.to_path_buf(), root.to_path_buf())],
    };
    let shared_ready = shared_index_ready(common)?;
    let shared_index = shared_index(common, &output.workspaces)?;
    // Hold the root, Git entry and registration only while reading this row.
    for (checkout, path) in roots {
        if output
            .workspaces
            .iter()
            .any(|workspace| workspace.root == path)
        {
            continue;
        }
        let identity = match WorkspaceIdentity::open(&path) {
            Ok(identity) => identity,
            Err(_)
                if path.try_exists().is_ok_and(|exists| !exists)
                    || (common.is_some()
                        && checkout
                            .join(".git")
                            .try_exists()
                            .is_ok_and(|exists| !exists)) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if identity
            .repository
            .as_ref()
            .map(|repo| repo.common_directory())
            != common
            || (common.is_some() && identity.worktree_root() != Some(&checkout))
        {
            continue;
        }
        after_listing(&path);
        let row = workspace_row(
            path.clone(),
            &identity.state,
            (shared_index.clone(), shared_ready),
            None,
        );
        // A disappearing checkout can make the read fail, or leave a perfectly
        // readable store for a checkout that is no longer the one listed.
        if identity.matches(&path) {
            output.workspaces.push(row?);
        }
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
            let Some(data) = listed_metadata(&entry)? else {
                continue;
            };
            if data.is_dir() {
                if !(current == directory
                    && (entry.file_name() == WORKTREES_FOLDER || entry.file_name() == "linked"))
                {
                    pending.push(path);
                }
            } else if data.is_file() {
                total = total.saturating_add(data.len());
            }
        }
    }
    Ok(total)
}

/// The metadata of one listed entry, or `None` when it left its folder after the listing:
/// SQLite deletes a database's journal when the transaction ends, and a running index writes
/// the folder an info read walks.
pub(super) fn listed_metadata(
    entry: &std::fs::DirEntry,
) -> Result<Option<std::fs::Metadata>, RiftError> {
    match entry.metadata() {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(disk(&entry.path(), error)),
    }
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

/// History and checkout data share the repository database and its write-ahead log.
pub(super) fn index_file_bytes(path: &Path) -> Result<u64, RiftError> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    Ok(file_bytes(path)?
        .unwrap_or(0)
        .saturating_add(file_bytes(Path::new(&wal))?.unwrap_or(0)))
}

pub(super) fn file_bytes(path: &Path) -> Result<Option<u64>, RiftError> {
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
    replace_file(file, &path)
}

/// Renames the staged `file` over `path`, also while another process reads `path`.
///
/// The rename is `std::fs::rename`, not `NamedTempFile::persist`: on Windows `persist`
/// refuses with `Access is denied` to replace a file a reader holds open, while
/// `std::fs::rename` retries that refusal as a POSIX-semantics rename, which replaces it.
/// A staged file the rename leaves behind is removed best effort.
pub(super) fn replace_file(file: tempfile::NamedTempFile, path: &Path) -> Result<(), RiftError> {
    let staged = file
        .into_temp_path()
        .keep()
        .map_err(|error| disk(path, error.error))?;
    std::fs::rename(&staged, path).map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        disk(path, error)
    })
}

pub(crate) struct SyncLock {
    _file: File,
    _lease: Option<std::sync::Arc<File>>,
}

impl SyncLock {
    /// Claims the sync lock in `directory`, past the readers of [`sync_running`]. It blocks
    /// the calling thread while such a reader holds the file.
    pub(super) fn claim(directory: &Path) -> Result<Self, RiftError> {
        let lease = rift_index::repository_generation::lease_linked_store(directory, true)
            .map_err(|error| disk(directory, error))?;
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
        match crate::election::lock_past_probes(&file) {
            Ok(()) => Ok(Self {
                _file: file,
                _lease: lease,
            }),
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
    sync: (&'static str, Option<u64>, &[String]),
) -> Result<u32, RiftError> {
    std::fs::create_dir_all(directory).map_err(|error| disk(directory, error))?;
    let lease = rift_index::repository_generation::lease_linked_store(directory, true)
        .map_err(|error| disk(directory, error))?;
    let path = directory.join(SYNC_LOG);
    regular_file(&path)?;
    let log = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .map_err(|error| disk(&path, error))?;
    crate::spawn::hold_output(&log, lease.as_deref()).map_err(|error| disk(&path, error))?;
    crate::spawn::spawn_detached_index(root, sync, log).map_err(|error| disk(&path, error))
}

pub(super) fn disk(path: &Path, error: io::Error) -> RiftError {
    errors::index::workspace_filesystem()
        .path(path)
        .source(error)
        .error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_history::fixture::{commit_all, git, init};

    #[cfg(target_os = "linux")]
    #[test]
    fn info_does_not_hold_other_linked_worktrees_open() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        init(&root);
        std::fs::write(root.join("lib.rs"), "pub fn example() {}")?;
        commit_all(&root, "add source");
        for name in ["one", "two", "three"] {
            git(&root, &["worktree", "add", "-q", "--detach", name, "HEAD"]);
        }
        let mut output = IndexInfo {
            workspaces: Vec::new(),
        };
        project_rows(&root, &mut output, |path| {
            let entries = std::fs::read_dir("/proc/self/fd").expect("process descriptors");
            for entry in entries.flatten() {
                if let Ok(held) = std::fs::read_link(entry.path())
                    && held.starts_with(&root)
                    && held.ends_with(".git")
                    && held != root.join(".git")
                {
                    assert_eq!(held, path.join(".git"));
                }
            }
        })?;
        assert_eq!(output.workspaces.len(), 4);
        Ok(())
    }

    #[test]
    fn removal_round_two_info_keeps_other_rows_when_a_listing_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        init(root);
        std::fs::write(root.join("lib.rs"), "pub fn example() {}")?;
        commit_all(root, "add source");
        for name in ["agent-a", "codex-1"] {
            git(root, &["worktree", "add", "-q", "--detach", name, "HEAD"]);
        }
        let mut output = IndexInfo {
            workspaces: Vec::new(),
        };
        project_rows(&root.canonicalize()?, &mut output, |path| {
            if !path.ends_with("agent-a") {
                return;
            }
            git(root, &["worktree", "remove", "--force", "agent-a"]);
            git(
                root,
                &["worktree", "add", "-q", "--detach", "agent-a", "HEAD"],
            );
            git(root, &["worktree", "remove", "--force", "codex-1"]);
        })?;
        let rows: Vec<_> = output.workspaces.into_iter().map(|row| row.root).collect();
        assert_eq!(rows, [root.canonicalize()?]);
        assert_eq!(info(root)?.workspaces.len(), 2);
        Ok(())
    }
}
