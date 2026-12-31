//! Where a store lives, how a server opens it, and how stale revisions leave.

use std::fs::{File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rift_core::constants::{INDEX_DATABASE_FILE_NAME, RIFT_STATE_DIRECTORY};
use rift_error::{RiftError, errors};
use rift_tracing::Held;

use crate::database::{
    StoreFiller, StoreReader, create_schema, drop_scope, find_scope, has_scope, scopes,
};
use crate::lock::{FILL_LOCK_NAME, LIVE_LOCK_NAME, lock_live, open_lock};
use crate::namespace::Namespace;

/// The folder inside the common git directory that holds every store file:
/// `.rift`, the spelling of every Rift state directory.
pub const STORE_FOLDER_NAME: &str = RIFT_STATE_DIRECTORY;

/// The file-name prefix every store file of one repository shares.
const STORE_FILE_PREFIX: &str = "store-";
/// The suffix of the database file one derivation revision fills.
const DATABASE_SUFFIX: &str = ".db";
/// The suffixes `SQLite` gives a WAL database's companion files.
const DATABASE_COMPANION_SUFFIXES: [&str; 2] = [".db-wal", ".db-shm"];
/// The suffix of the lock every live server holds shared.
const LIVE_LOCK_SUFFIX: &str = ".live.lock";
/// The suffix of the lock the one filler holds exclusively.
const FILL_LOCK_SUFFIX: &str = ".fill.lock";

/// Where one derivation revision's store lives: the `.rift/` folder of the
/// common git directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreLocation {
    folder: PathBuf,
    revision: String,
    shared: bool,
}

impl StoreLocation {
    /// The store for `revision` inside `<common_git_directory>/.rift/`.
    #[must_use]
    pub fn new(common_git_directory: &Path, revision: &str) -> Self {
        Self {
            folder: common_git_directory.join(STORE_FOLDER_NAME),
            revision: revision.to_owned(),
            shared: false,
        }
    }

    /// The history scope in the common Git directory's repository index.
    #[must_use]
    pub fn repository(common_git_directory: &Path, revision: &str) -> Self {
        Self {
            shared: true,
            ..Self::new(common_git_directory, revision)
        }
    }

    /// Whether an existing database already contains this history scope.
    ///
    /// # Errors
    /// Returns a database error when an existing repository index cannot be read.
    pub fn has_scope(&self) -> Result<bool, RiftError> {
        let path = self.database();
        if !path.try_exists().map_err(|e| {
            errors::history_store::folder()
                .operation("locate history database")
                .path(&path)
                .detail(e)
                .error()
        })? {
            return Ok(false);
        }
        if self.shared {
            has_scope(&path, &self.revision)
        } else {
            Ok(true)
        }
    }

    /// The folder the store's files sit in.
    #[must_use]
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The derivation revision this store's rows were derived under.
    #[must_use]
    pub fn revision(&self) -> &str {
        &self.revision
    }

    /// The path of `revision`'s file carrying `suffix`.
    fn file(&self, revision: &str, suffix: &str) -> PathBuf {
        self.folder
            .join(format!("{}{revision}{suffix}", self.prefix()))
    }

    const fn prefix(&self) -> &'static str {
        if self.shared {
            "history-"
        } else {
            STORE_FILE_PREFIX
        }
    }

    /// The physical database holding this location's history scope.
    #[must_use]
    pub fn database(&self) -> PathBuf {
        if self.shared {
            self.folder.join(INDEX_DATABASE_FILE_NAME)
        } else {
            self.file(&self.revision, DATABASE_SUFFIX)
        }
    }
}

/// What one sweep removed, and what it could not remove.
#[derive(Debug, Default)]
pub struct SweptRevisions {
    deleted: Vec<String>,
    failures: Vec<RiftError>,
}

impl SweptRevisions {
    /// The derivation revisions whose files the sweep deleted, sorted.
    #[must_use]
    pub fn deleted(&self) -> &[String] {
        &self.deleted
    }

    /// The released revisions the sweep could not take: a live lock it could
    /// not open or try, and a deletion the filesystem refused.
    #[must_use]
    pub fn failures(&self) -> &[RiftError] {
        &self.failures
    }
}

/// One server's open store: its resolved location and the live lock it holds
/// for as long as the server runs.
#[derive(Debug)]
pub struct HistoryStore {
    location: StoreLocation,
    scope: Namespace,
    live: Arc<Held<File>>,
}

impl HistoryStore {
    /// Opens or creates the store and takes its live lock shared, which keeps
    /// every sweep off its files while this handle lives. Incompatible history tables
    /// are rebuilt within their scope, preserving other derivations in the same file.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the folder refuses the store, the live
    /// lock cannot be held, or `SQLite` refuses the file.
    pub fn open(location: &StoreLocation) -> Result<Self, RiftError> {
        Self::open_checked(location, &mut || {})
    }

    pub(crate) fn open_checked(
        location: &StoreLocation,
        after_scope: &mut dyn FnMut(),
    ) -> Result<Self, RiftError> {
        std::fs::create_dir_all(&location.folder).map_err(|source| {
            errors::history_store::folder()
                .operation("create store folder")
                .path(&location.folder)
                .detail(source)
                .error()
        })?;
        if location.shared {
            for _ in 0..crate::lock::LIVE_LOCK_ATTEMPTS_MAX {
                let scope = create_schema(&location.database(), Some(&location.revision))?;
                let key = scope
                    .id()
                    .ok_or_else(|| {
                        errors::history_store::database()
                            .operation("read history scopes")
                            .detail("repository scope has no ID")
                            .error()
                    })?
                    .to_string();
                after_scope();
                let live = lock_live(&location.file(&key, LIVE_LOCK_SUFFIX))?;
                // No SQL writer is held while waiting for the live lock. A sweep can
                // retire this scope before that lock is acquired; retry its new ID.
                if find_scope(&location.database(), &location.revision)? == Some(scope) {
                    return Ok(Self {
                        location: location.clone(),
                        scope,
                        live: Arc::new(live),
                    });
                }
            }
            return errors::history_store::lock_unstable()
                .path(&location.folder)
                .attempts(crate::lock::LIVE_LOCK_ATTEMPTS_MAX)
                .fail();
        }
        let live = lock_live(&location.file(&location.revision, LIVE_LOCK_SUFFIX))?;
        let scope = create_schema(&location.database(), None)?;
        Ok(Self {
            location: location.clone(),
            scope,
            live: Arc::new(live),
        })
    }

    /// Where the store opened.
    #[must_use]
    pub const fn location(&self) -> &StoreLocation {
        &self.location
    }

    /// Opens read connections to this store.
    #[must_use]
    pub fn reader(&self) -> StoreReader {
        StoreReader::new(self.location.database(), self.scope, Arc::clone(&self.live))
    }

    /// The file whose lock names this store's one writer. Every open of the same store
    /// answers the same path, so the lanes of one process share their filler by it.
    #[must_use]
    pub fn fill_lock_path(&self) -> PathBuf {
        let key = self
            .scope
            .id()
            .map_or_else(|| self.location.revision.clone(), |id| id.to_string());
        self.location.file(&key, FILL_LOCK_SUFFIX)
    }

    /// Takes the fill lock and a write connection, or `None` while another
    /// server's history task fills this store.
    ///
    /// The attempt is recorded as `history.fill`: its outcome, and the time the
    /// filler keeps the lock. The hold is lifelong: the history task that takes it
    /// keeps it from then on, so the stall report leaves it out.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the fill lock cannot be opened or tried, or
    /// `SQLite` refuses the write connection.
    pub fn filler(&self) -> Result<Option<StoreFiller>, RiftError> {
        let path = self.fill_lock_path();
        let lock = open_lock(&path).map_err(|source| {
            errors::history_store::folder()
                .operation("open fill lock")
                .path(&path)
                .detail(source)
                .error()
        })?;
        match rift_tracing::lock(FILL_LOCK_NAME)
            .lifelong()
            .try_acquire(|| lock.try_lock().map(|()| lock))
        {
            Ok(fill) => StoreFiller::open(
                &self.location.database(),
                fill,
                self.scope,
                Arc::clone(&self.live),
            )
            .map(Some),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(source)) => errors::history_store::folder()
                .operation("lock fill")
                .path(&path)
                .detail(source)
                .fail(),
        }
    }

    /// Drops each other released derivation in this layout while holding its live lock
    /// exclusively. In the repository index this removes only the scope's own tables.
    /// A standalone location sweeps the files belonging to its released revisions.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the folder cannot be listed. A live lock the
    /// sweep cannot open or try, and a file the filesystem refuses to delete,
    /// are reported in [`SweptRevisions::failures`] and leave the rest of the
    /// sweep running.
    pub fn sweep(&self) -> Result<SweptRevisions, RiftError> {
        if self.location.shared {
            let mut swept = SweptRevisions::default();
            for (scope, revision) in scopes(&self.location.database())? {
                if scope != self.scope {
                    let key = scope
                        .id()
                        .ok_or_else(|| {
                            errors::history_store::database()
                                .operation("read history scopes")
                                .detail("repository scope has no ID")
                                .error()
                        })?
                        .to_string();
                    self.sweep_revision(
                        &revision,
                        &key,
                        Some(scope),
                        &self.location.file(&key, LIVE_LOCK_SUFFIX),
                        &mut swept,
                    );
                }
            }
            swept.deleted.sort();
            return Ok(swept);
        }
        let folder = &self.location.folder;
        let entries = std::fs::read_dir(folder).map_err(|source| {
            errors::history_store::folder()
                .operation("list store folder")
                .path(folder)
                .detail(source)
                .error()
        })?;
        let mut swept = SweptRevisions::default();
        for entry in entries {
            let entry = entry.map_err(|source| {
                errors::history_store::folder()
                    .operation("list store folder")
                    .path(folder)
                    .detail(source)
                    .error()
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(revision) = name
                .strip_prefix(self.location.prefix())
                .and_then(|rest| rest.strip_suffix(LIVE_LOCK_SUFFIX))
            else {
                continue;
            };
            if revision == self.location.revision {
                continue;
            }
            self.sweep_revision(revision, revision, None, &entry.path(), &mut swept);
        }
        swept.deleted.sort();
        Ok(swept)
    }

    /// Deletes one released revision's files, its live lock last, while
    /// holding that lock exclusively. A lock another server holds is skipped;
    /// a lock the sweep cannot open or try is recorded in `swept.failures`.
    fn sweep_revision(
        &self,
        revision: &str,
        key: &str,
        scope: Option<Namespace>,
        live: &Path,
        swept: &mut SweptRevisions,
    ) {
        let lock = match lock_released(live) {
            Ok(Some(lock)) => lock,
            Ok(None) => return,
            Err(failure) => {
                swept.failures.push(failure);
                return;
            }
        };
        let mut files = Vec::new();
        if scope.is_none() {
            files.extend(
                std::iter::once(DATABASE_SUFFIX)
                    .chain(DATABASE_COMPANION_SUFFIXES)
                    .map(|suffix| self.location.file(revision, suffix)),
            );
            // The exclusive live lock keeps the revision's openers off this file.
            let database = self.location.file(revision, DATABASE_SUFFIX);
            files.push(rift_core::database_open_lock_path(&database));
        }
        files.push(self.location.file(key, FILL_LOCK_SUFFIX));
        for file in files {
            if let Err(failure) = remove_released(&file) {
                // Keep the scope and live lock until every companion file is gone,
                // so a later sweep can retry a refused deletion.
                swept.failures.push(failure);
                return;
            }
        }
        if let Some(scope) = scope
            && let Err(error) = drop_scope(&self.location.database(), revision, scope)
        {
            swept.failures.push(error);
            return;
        }
        if let Err(failure) = remove_released(live) {
            swept.failures.push(failure);
            return;
        }
        drop(lock);
        swept.deleted.push(revision.to_owned());
    }
}

/// Takes a revision's live lock at `live` exclusively; `None` while a server
/// holds it shared. The attempt is recorded as `history.live` in exclusive
/// mode, so a skip and a failure each end its wait with the outcome `refused`.
///
/// std's `try_lock` separates the two outcomes: `TryLockError::WouldBlock`
/// when the lock "is held by another handle/process", and
/// `TryLockError::Error` for "an I/O error on the file", which never carries
/// `ErrorKind::WouldBlock`.
fn lock_released(live: &Path) -> Result<Option<Held<File>>, RiftError> {
    let lock = open_lock(live).map_err(|source| {
        errors::history_store::folder()
            .operation("open swept live lock")
            .path(live)
            .detail(source)
            .error()
    })?;
    match rift_tracing::lock(LIVE_LOCK_NAME)
        .exclusive()
        .try_acquire(|| lock.try_lock().map(|()| lock))
    {
        Ok(held) => Ok(Some(held)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(source)) => errors::history_store::folder()
            .operation("lock swept live lock")
            .path(live)
            .detail(source)
            .fail(),
    }
}

/// Deletes one file of a released revision; an absent file is already gone.
fn remove_released(file: &Path) -> Result<(), RiftError> {
    match std::fs::remove_file(file) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => errors::history_store::folder()
            .operation("delete swept store file")
            .path(file)
            .detail(source)
            .fail(),
    }
}
