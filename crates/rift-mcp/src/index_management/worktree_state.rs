//! The state of each worktree of a repository, stored beside its shared index so the CLI
//! reads it without a running server.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_error::{RiftError, errors};
use rift_history::Repository;

use super::state::{disk, ensure_directory};

/// The folder below the shared state folder that holds one record file per worktree.
const RECORDS_FOLDER: &str = "worktree-state";
/// Most bytes one record file holds.
const RECORD_BYTES_MAX: u64 = 1024;
/// Most record files one read lists.
const RECORDS_MAX: usize = 4096;

/// Serializes every read-modify-write of a record within this process, so a state write
/// and an activity write never replace each other's newer field.
static RECORDS: Mutex<()> = Mutex::new(());

/// Where one worktree stands in the index.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "state")]
pub enum WorktreeState {
    /// The index matches the live files.
    Indexed {
        /// The `HEAD` commit the index was built at.
        head: String,
        /// When the build finished, in milliseconds since the Unix epoch.
        indexed_at: u64,
        /// The identity of the working tree the build read: equal while no file differs
        /// from what was indexed.
        tree: String,
        /// Symbols the index holds.
        symbols: u64,
        /// Edges the index holds.
        edges: u64,
    },
    /// A build runs.
    Indexing {
        /// Share of the build that is done, from 0 to 100.
        percent: u8,
    },
    /// The worktree waits for its build.
    Queued,
    /// The worktree has no index, or left the index.
    NotIndexed,
}

/// One worktree's stored record.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeRecord {
    /// The Git worktree name; `None` for the main worktree.
    pub name: Option<String>,
    /// When the checkout was created, in milliseconds since the Unix epoch, as
    /// `WorktreeEntry` lists it; `None` for the main worktree. A record whose creation
    /// differs from the live checkout's belongs to a removed checkout of the same name.
    pub created: Option<u64>,
    /// The latest activity, in milliseconds since the Unix epoch: the worktree was
    /// created, its `HEAD` moved, a read named it, or a sync ran for it.
    pub activity: u64,
    /// The state of the worktree.
    pub state: WorktreeState,
}

/// One live worktree with its stored state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    /// The Git worktree name; `None` for the main worktree.
    pub name: Option<String>,
    /// The canonical root folder of the checkout.
    pub root: PathBuf,
    /// When the checkout was created, in milliseconds since the Unix epoch; `None` for the
    /// main worktree or where the file system records no time.
    pub created: Option<u64>,
    /// The latest activity, in milliseconds since the Unix epoch.
    pub activity: u64,
    /// The state of the worktree.
    pub state: WorktreeState,
    /// The branch the checkout has; `None` when `HEAD` is detached.
    pub branch: Option<String>,
    /// The commit `HEAD` names, as full hex; `None` on an unborn branch.
    pub head: Option<String>,
}

/// Milliseconds since the Unix epoch of `time`, zero before it.
#[must_use]
pub fn unix_millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    })
}

fn records_directory(repository: &Repository) -> PathBuf {
    repository
        .common_directory()
        .join(RIFT_STATE_DIRECTORY)
        .join(RECORDS_FOLDER)
}

/// The record file of the worktree `name`; the prefix keeps a linked worktree named
/// `main` apart from the main worktree.
fn record_file(name: Option<&str>) -> String {
    name.map_or_else(
        || "main.json".to_owned(),
        |name| format!("linked-{name}.json"),
    )
}

fn open_repository(root: &Path) -> Result<Option<Repository>, RiftError> {
    match Repository::open(root) {
        Ok(repository) => Ok(Some(repository)),
        Err(error) if error.slug() == errors::history::unversioned::SLUG => Ok(None),
        Err(error) => Err(error),
    }
}

fn refuse(path: &Path, message: &str) -> RiftError {
    disk(path, io::Error::other(message.to_owned()))
}

/// Stores `record` for the repository that holds `root`. A folder outside any Git
/// repository has no worktrees and stores nothing.
///
/// # Errors
/// Reports a name that is not one folder name, or an unwritable state folder.
pub fn write_worktree_record(root: &Path, record: &WorktreeRecord) -> Result<(), RiftError> {
    let _held = RECORDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    write_record(root, record)
}

/// Stores `state` for the worktree `name` created at `created`, keeping the activity the
/// record holds now: an activity stored since the caller last read the record stays.
///
/// # Errors
/// Reports a name that is not one folder name, or an unwritable state folder.
pub fn set_worktree_state(
    root: &Path,
    (name, created): (Option<&str>, Option<u64>),
    state: WorktreeState,
) -> Result<(), RiftError> {
    update_record(root, name, created, |record| record.state = state)
}

/// Stores the worktree at `root` as indexed at the commit `HEAD` names and the working tree
/// it holds now, with the totals the index holds, and as active now. When more than `limit`
/// worktrees are indexed, the oldest others leave the index, as they do when a read names a
/// newer worktree: never the main worktree and never `root`. Their indexes stay on disk.
///
/// # Errors
/// Reports a root that is no worktree of its repository, an unreadable working tree, or an
/// unwritable state folder.
pub fn record_worktree_synced(
    root: &Path,
    (symbols, edges): (u64, u64),
    limit: usize,
) -> Result<(), RiftError> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let entries = worktree_states(&root)?;
    let Some(entry) = entries.iter().find(|entry| entry.root == root) else {
        return Ok(());
    };
    let now = unix_millis(SystemTime::now());
    let tree = Repository::open(&entry.root)?.working_tree_identity()?;
    let identity = (entry.name.as_deref(), entry.created);
    set_worktree_state(
        &root,
        identity,
        WorktreeState::Indexed {
            head: entry.head.clone().unwrap_or_default(),
            indexed_at: now,
            tree,
            symbols,
            edges,
        },
    )?;
    set_worktree_activity(&root, identity, now)?;
    let held = |entry: &WorktreeEntry| matches!(entry.state, WorktreeState::Indexed { .. });
    let mut others: Vec<WorktreeEntry> = worktree_states(&root)?
        .into_iter()
        .filter(|other| other.name.is_some() && other.root != root && held(other))
        .collect();
    let reserved = 1 + usize::from(entry.name.is_some());
    let kept = limit.saturating_sub(reserved);
    if others.len() <= kept {
        return Ok(());
    }
    others.sort_by_key(|other| std::cmp::Reverse(other.activity));
    for other in others.into_iter().skip(kept) {
        set_worktree_state(
            &root,
            (other.name.as_deref(), other.created),
            WorktreeState::NotIndexed,
        )?;
    }
    Ok(())
}

/// Stores `activity` for the worktree `name` created at `created`, keeping the state the
/// record holds now.
///
/// # Errors
/// Reports a name that is not one folder name, or an unwritable state folder.
pub fn set_worktree_activity(
    root: &Path,
    (name, created): (Option<&str>, Option<u64>),
    activity: u64,
) -> Result<(), RiftError> {
    update_record(root, name, created, |record| record.activity = activity)
}

fn update_record(
    root: &Path,
    name: Option<&str>,
    created: Option<u64>,
    change: impl FnOnce(&mut WorktreeRecord),
) -> Result<(), RiftError> {
    let Some(repository) = open_repository(root)? else {
        return Ok(());
    };
    let _held = RECORDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = records_directory(&repository).join(record_file(name));
    let mut record = read_record(&path)?
        .filter(|record| record.created == created)
        .unwrap_or_else(|| WorktreeRecord {
            name: name.map(str::to_owned),
            created,
            activity: created.unwrap_or(0),
            state: WorktreeState::NotIndexed,
        });
    change(&mut record);
    write_record(root, &record)
}

fn write_record(root: &Path, record: &WorktreeRecord) -> Result<(), RiftError> {
    let Some(repository) = open_repository(root)? else {
        return Ok(());
    };
    let directory = records_directory(&repository);
    if let Some(name) = record.name.as_deref()
        && (name.is_empty() || name.contains(['/', '\\']) || name == "." || name == "..")
    {
        return Err(refuse(&directory, "worktree name is not one folder name"));
    }
    if matches!(record.state, WorktreeState::Indexing { percent } if percent > 100) {
        return Err(refuse(&directory, "indexing progress exceeds 100 percent"));
    }
    ensure_directory(&directory)?;
    std::fs::create_dir_all(&directory).map_err(|error| disk(&directory, error))?;
    let path = directory.join(record_file(record.name.as_deref()));
    let mut file =
        tempfile::NamedTempFile::new_in(&directory).map_err(|error| disk(&path, error))?;
    serde_json::to_writer(&mut file, record)
        .map_err(|error| disk(&path, io::Error::other(error)))?;
    file.flush().map_err(|error| disk(&path, error))?;
    file.persist(&path)
        .map_err(|error| disk(&path, error.error))?;
    Ok(())
}

fn read_record(path: &Path) -> Result<Option<WorktreeRecord>, RiftError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(disk(path, error)),
    };
    let data = file.metadata().map_err(|error| disk(path, error))?;
    if !data.is_file() || data.len() > RECORD_BYTES_MAX {
        return Err(refuse(
            path,
            "worktree record is not a bounded regular file",
        ));
    }
    let record: WorktreeRecord = serde_json::from_reader(file.take(RECORD_BYTES_MAX))
        .map_err(|error| disk(path, io::Error::other(error)))?;
    if matches!(record.state, WorktreeState::Indexing { percent } if percent > 100) {
        return Err(refuse(path, "indexing progress exceeds 100 percent"));
    }
    Ok(Some(record))
}

/// The worktrees of the repository that holds `root` with their stored state, the main
/// worktree first, then the others from the newest activity to the oldest. A worktree
/// without a record, or whose record names another creation (a removed checkout of the
/// same name), is not indexed, and its activity is its creation time. A record of a
/// worktree that no longer exists is ignored. Reads without starting the server or
/// creating state. A folder outside any Git repository lists nothing.
///
/// # Errors
/// Reports unreadable worktrees or a stale or corrupt record file.
pub fn worktree_states(root: &Path) -> Result<Vec<WorktreeEntry>, RiftError> {
    let Some(repository) = open_repository(root)? else {
        return Ok(Vec::new());
    };
    let directory = records_directory(&repository);
    let worktrees = repository.worktrees()?;
    if worktrees.len() > RECORDS_MAX {
        return Err(refuse(&directory, "repository exceeds its worktree bound"));
    }
    let mut entries = Vec::with_capacity(worktrees.len());
    for worktree in worktrees {
        let path = directory.join(record_file(worktree.name()));
        let created = worktree.created().map(unix_millis);
        let record = read_record(&path)?.filter(|record| record.created == created);
        let (activity, state) = record.map_or_else(
            || (created.unwrap_or(0), WorktreeState::NotIndexed),
            |record| (record.activity, record.state),
        );
        entries.push(WorktreeEntry {
            name: worktree.name().map(str::to_owned),
            root: worktree.root().to_path_buf(),
            created,
            activity,
            state,
            branch: worktree.branch().map(str::to_owned),
            head: worktree
                .head()
                .map(rift_history::ResolvedRevision::commit_id),
        });
    }
    entries.sort_by(|left, right| {
        left.name
            .is_some()
            .cmp(&right.name.is_some())
            .then_with(|| right.activity.cmp(&left.activity))
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(entries)
}
