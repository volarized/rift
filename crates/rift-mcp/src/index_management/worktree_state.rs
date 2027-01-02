//! The state of each worktree of a repository, stored beside its shared index so the CLI
//! reads it without a running server.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_error::RiftError;
use rift_history::{Repository, WorkingTreeRows};

use super::state::{disk, ensure_directory, replace_file};

/// The folder below the shared state folder that holds one record file per worktree.
const RECORDS_FOLDER: &str = "worktree-state";
/// Most bytes one record file holds: the most rows of a working tree with the longest paths.
const RECORD_BYTES_MAX: u64 = 1024 * 1024;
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
        /// The files that differed from the commit when the build read the working tree;
        /// `None` when too many differed to store, and then the next look indexes again.
        tree: Option<WorkingTreeRows>,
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
    /// The `HEAD` commit of the latest build of this worktree's own index, kept when the
    /// worktree leaves the index: the index stays on disk, and a later build starts from it.
    pub built: Option<String>,
}

/// The project folder inside its checkout, shared by every checkout of that project.
fn project_path(repository: &Repository) -> &Path {
    repository
        .root()
        .strip_prefix(repository.worktree_root())
        .unwrap_or(Path::new(""))
}

/// Joining an empty path would add a separator to the checkout name in answers.
pub(crate) fn project_root(repository: &Repository, checkout: &Path) -> PathBuf {
    let relative = project_path(repository);
    if relative.as_os_str().is_empty() {
        checkout.to_path_buf()
    } else {
        checkout.join(relative)
    }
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
    /// The `HEAD` commit of the latest build of the worktree's own index, kept after the
    /// worktree leaves the index.
    pub built: Option<String>,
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
    let mut directory = repository
        .common_directory()
        .join(RIFT_STATE_DIRECTORY)
        .join(RECORDS_FOLDER);
    // Prefix each component so project folders cannot collide with receipt file names.
    for component in project_path(repository).components() {
        let mut name = std::ffi::OsString::from("project-");
        name.push(component.as_os_str());
        directory.push(name);
    }
    directory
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
        Err(error) if rift_history::is_live_only(&error) => Ok(None),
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
    update_record(root, name, created, |record| {
        if let WorktreeState::Indexed { head, .. } = &state {
            record.built = Some(head.clone());
        }
        record.state = state;
    })
}

/// One worktree as it was before a build of it: the state [`record_worktree_synced`] stores
/// when the build succeeds.
#[derive(Clone, Debug)]
pub struct MeasuredWorktree {
    entry: WorktreeEntry,
    tree: Option<WorkingTreeRows>,
}

impl MeasuredWorktree {
    /// Reads the commit `HEAD` names at `root` and the files that differ from it, before the
    /// build reads the tree: a commit or an edit made while the build runs no longer matches
    /// what is stored, and the worktree is indexed again. `None` when `root` is no worktree
    /// of a repository.
    ///
    /// # Errors
    /// Reports unreadable worktrees or a working tree whose status cannot be read.
    pub fn read(root: &Path) -> Result<Option<Self>, RiftError> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let Some(entry) = worktree_states(&root)?
            .into_iter()
            .find(|entry| entry.root == root)
        else {
            return Ok(None);
        };
        let tree = Repository::open(&entry.root)?.working_tree_rows()?;
        Ok(Some(Self { entry, tree }))
    }
}

/// Stores `measured` as indexed at the commit and the working tree it held before its build,
/// with the totals the index holds, and as active now. When more than `limit` worktrees are
/// indexed, the oldest others leave the index, as they do when a read names a newer worktree:
/// never the main worktree and never the measured one. Their indexes stay on disk.
///
/// # Errors
/// Reports unreadable worktrees, or an unwritable state folder.
pub fn record_worktree_synced(
    measured: MeasuredWorktree,
    (symbols, edges): (u64, u64),
    limit: usize,
) -> Result<(), RiftError> {
    let MeasuredWorktree { entry, tree } = measured;
    let root = entry.root;
    let now = unix_millis(SystemTime::now());
    let identity = (entry.name.as_deref(), entry.created);
    set_worktree_state(
        &root,
        identity,
        WorktreeState::Indexed {
            head: entry.head.unwrap_or_default(),
            indexed_at: now,
            tree,
            symbols,
            edges,
        },
    )?;
    set_worktree_activity(&root, identity, now)?;
    for other in leaving_worktrees(&worktree_states(&root)?, &root, limit) {
        set_worktree_state(
            &root,
            (other.name.as_deref(), other.created),
            WorktreeState::NotIndexed,
        )?;
    }
    Ok(())
}

/// The indexed worktrees that leave the index when the worktree at `root` is indexed and
/// `limit` worktrees fit: the oldest by activity, never the main worktree and never `root`.
#[must_use]
pub fn leaving_worktrees(
    entries: &[WorktreeEntry],
    root: &Path,
    limit: usize,
) -> Vec<WorktreeEntry> {
    let held = |entry: &WorktreeEntry| matches!(entry.state, WorktreeState::Indexed { .. });
    let mut others: Vec<WorktreeEntry> = entries
        .iter()
        .filter(|other| other.name.is_some() && other.root != root && held(other))
        .cloned()
        .collect();
    let linked = entries
        .iter()
        .any(|entry| entry.root == root && entry.name.is_some());
    let reserved = 1 + usize::from(linked);
    let kept = limit.saturating_sub(reserved);
    others.sort_by_key(|other| std::cmp::Reverse(other.activity));
    others.into_iter().skip(kept).collect()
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
            built: None,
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
    let stored =
        serde_json::to_vec(record).map_err(|error| disk(&path, io::Error::other(error)))?;
    if u64::try_from(stored.len()).unwrap_or(u64::MAX) > RECORD_BYTES_MAX {
        return Err(refuse(&path, "worktree record exceeds its size bound"));
    }
    let mut file =
        tempfile::NamedTempFile::new_in(&directory).map_err(|error| disk(&path, error))?;
    file.write_all(&stored)
        .map_err(|error| disk(&path, error))?;
    file.flush().map_err(|error| disk(&path, error))?;
    replace_file(file, &path)
}

/// The record at `path` for a listing: a record the disk refuses to read leaves its own
/// worktree not indexed and hides no other worktree.
fn listed_record(path: &Path) -> Option<WorktreeRecord> {
    read_record(path).unwrap_or_else(|error| {
        warn_unreadable(path, &error);
        None
    })
}

fn warn_unreadable(path: &Path, error: &dyn std::fmt::Display) {
    rift_tracing::warn!(
        component = "index",
        operation = "worktree.state",
        record = %path.display(),
        %error,
        "the stored state of a worktree cannot be read, so the worktree counts as not indexed"
    );
}

/// The record at `path`, or `None` without one. A record that is damaged or has another form
/// is none, and the next state replaces it.
///
/// # Errors
/// Reports a record the disk refuses to read: what it holds is not known, so nothing may
/// replace or delete it.
fn read_record(path: &Path) -> Result<Option<WorktreeRecord>, RiftError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(disk(path, error)),
    };
    let data = file.metadata().map_err(|error| disk(path, error))?;
    if !data.is_file() || data.len() > RECORD_BYTES_MAX {
        warn_unreadable(path, &"worktree record is not a bounded regular file");
        return Ok(None);
    }
    let mut text = Vec::new();
    file.take(RECORD_BYTES_MAX)
        .read_to_end(&mut text)
        .map_err(|error| disk(path, error))?;
    let record: WorktreeRecord = match serde_json::from_slice(&text) {
        Ok(record) => record,
        Err(error) => {
            warn_unreadable(path, &error);
            return Ok(None);
        }
    };
    if matches!(record.state, WorktreeState::Indexing { percent } if percent > 100) {
        warn_unreadable(path, &"indexing progress exceeds 100 percent");
        return Ok(None);
    }
    Ok(Some(record))
}

/// The worktrees of the repository that holds `root` with their stored state, the main
/// worktree first, then the others from the newest activity to the oldest. A worktree
/// without a readable record, or whose record names another creation (a removed checkout of
/// the same name), is not indexed, and its activity is its creation time. A record of a
/// worktree that no longer exists is ignored. Reads without starting the server or
/// creating state. A folder outside any Git repository lists nothing.
///
/// # Errors
/// Reports unreadable worktrees.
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
        let record = listed_record(&path).filter(|record| record.created == created);
        let (activity, state, built) = record.map_or_else(
            || (created.unwrap_or(0), WorktreeState::NotIndexed, None),
            |record| (record.activity, record.state, record.built),
        );
        entries.push(WorktreeEntry {
            name: worktree.name().map(str::to_owned),
            root: project_root(&repository, worktree.root()),
            created,
            activity,
            state,
            built,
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

/// Deletes the stored records of worktrees that no longer exist, or whose record names
/// another creation (a removed checkout of the same name), and damaged records, and answers
/// how many it deleted. The record of a present worktree that the disk refuses to read stays.
/// A folder outside any Git repository has none.
///
/// # Errors
/// Reports unreadable worktrees, or a record file the disk refuses to delete.
pub fn prune_removed_worktrees(root: &Path) -> Result<usize, RiftError> {
    prune_worktree_records(root, || Ok(()))
}

pub(super) fn prune_worktree_records(
    root: &Path,
    after_listing: impl FnOnce() -> Result<(), RiftError>,
) -> Result<usize, RiftError> {
    let Some(repository) = open_repository(root)? else {
        return Ok(0);
    };
    let directory = records_directory(&repository);
    let registered: std::collections::BTreeMap<_, _> = repository
        .registered_worktree_identities()?
        .into_iter()
        .map(|(name, created)| (record_file(name.as_deref()), created.map(unix_millis)))
        .collect();
    after_listing()?;
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(disk(&directory, error)),
    };
    let _held = RECORDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut deleted = 0;
    for (read, entry) in entries.enumerate() {
        if read >= RECORDS_MAX {
            return Err(refuse(&directory, "repository exceeds its worktree bound"));
        }
        let entry = entry.map_err(|error| disk(&directory, error))?;
        if !entry
            .file_type()
            .map_err(|error| disk(&entry.path(), error))?
            .is_file()
        {
            continue;
        }
        let file = entry.file_name().to_string_lossy().into_owned();
        if std::path::Path::new(&file)
            .extension()
            .is_none_or(|extension| extension != "json")
        {
            continue;
        }
        let path = entry.path();
        let record = match read_record(&path) {
            Ok(record) => record,
            Err(error) => {
                warn_unreadable(&path, &error);
                continue;
            }
        };
        let current = record
            .as_ref()
            .is_some_and(|record| registered.get(&file) == Some(&record.created));
        if current {
            continue;
        }
        // Git can register a worktree after the listing, before its record is read.
        let registered_now = repository.registered_worktree_identities()?;
        let current = record.is_some_and(|record| {
            registered_now.into_iter().any(|(name, created)| {
                record_file(name.as_deref()) == file && created.map(unix_millis) == record.created
            })
        });
        if !current {
            std::fs::remove_file(&path).map_err(|error| disk(&path, error))?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Whether the index of `entry` matches the worktree as it is now: indexed at the commit
/// `HEAD` names, with no file changed since the build read the working tree.
///
/// # Errors
/// Reports a repository or a working tree status that cannot be read.
pub fn worktree_current(entry: &WorktreeEntry) -> Result<bool, RiftError> {
    let WorktreeState::Indexed {
        head,
        tree: Some(tree),
        ..
    } = &entry.state
    else {
        return Ok(false);
    };
    if entry.head.as_deref() != Some(head.as_str()) {
        return Ok(false);
    }
    Repository::open(&entry.root)?.working_tree_matches(tree)
}

/// The index a build of a worktree starts from, and how far the worktree is from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncStart {
    /// The worktree whose index the build starts from, `None` for the main worktree.
    pub from: Option<String>,
    /// Whether that is the index the worktree itself left on disk.
    pub own: bool,
    /// How many files differ between that index and the worktree.
    pub files_differ: u64,
}

/// The index a build of the worktree at `root` starts from: the index it holds or left on
/// disk, else the index of the main worktree or the most recently active worktree that is
/// indexed. `None` when no index exists to start from, or the commit it was built at is no
/// longer in the repository.
///
/// # Errors
/// Reports a repository or a working tree status that cannot be read.
pub fn sync_start(root: &Path) -> Result<Option<SyncStart>, RiftError> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let entries = worktree_states(&root)?;
    let Some(target) = entries.iter().find(|entry| entry.root == root) else {
        return Ok(None);
    };
    let own = target.built.clone().map(|head| (target, head, true));
    let peer = || {
        entries
            .iter()
            .filter(|other| other.root != root)
            .find_map(|other| match &other.state {
                WorktreeState::Indexed { head, .. } => Some((other, head.clone(), false)),
                _ => None,
            })
    };
    let Some((source, built, is_own)) = own.or_else(peer) else {
        return Ok(None);
    };
    let repository = Repository::open(&root)?;
    let Ok(built) = repository.resolve(&built) else {
        return Ok(None);
    };
    let Some(head) = target.head.as_deref() else {
        return Ok(None);
    };
    let head = repository.resolve(head)?;
    let blobs = |revision| -> Result<std::collections::BTreeMap<String, String>, RiftError> {
        Ok(repository
            .tree_files(revision, &|_| true)?
            .into_iter()
            .map(|file| (file.path().to_owned(), file.blob_id()))
            .collect())
    };
    let before = blobs(&built)?;
    let after = blobs(&head)?;
    let mut differ: std::collections::BTreeSet<String> = before
        .iter()
        .filter(|(path, blob)| after.get(*path) != Some(*blob))
        .map(|(path, _)| path.clone())
        .collect();
    differ.extend(
        after
            .keys()
            .filter(|path| !before.contains_key(*path))
            .cloned(),
    );
    differ.extend(repository.working_tree_changes()?);
    Ok(Some(SyncStart {
        from: source.name.clone(),
        own: is_own,
        files_differ: u64::try_from(differ.len()).unwrap_or(u64::MAX),
    }))
}
