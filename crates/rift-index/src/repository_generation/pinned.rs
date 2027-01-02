use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use rift_core::SourceVisibility;
use rift_error::RiftError;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};

use super::{RepositoryView, commit_selection};
use crate::repository_content::{WRITE_WAIT, storage_error};

/// A read-only WAL snapshot shared by the lexical operations of one admitted request.
/// Dropping the last handle releases the read transaction and permits WAL truncation.
#[derive(Debug, Clone)]
pub struct RepositoryRead {
    generation: i64,
    pinned_edit: bool,
    selection: Arc<str>,
    path: PathBuf,
    reader: Arc<Mutex<Connection>>,
}

impl RepositoryRead {
    /// The repository-local generation selected inside this read transaction.
    #[must_use]
    pub const fn generation(&self) -> i64 {
        self.generation
    }

    /// The source selection whose retained commits a history read answers from.
    pub(crate) fn selection(&self) -> &str {
        &self.selection
    }

    /// This snapshot with its history read over the commits retained with the files
    /// `visibility` admits.
    #[must_use]
    pub fn selecting(self, visibility: &SourceVisibility) -> Self {
        Self {
            selection: commit_selection(visibility),
            ..self
        }
    }

    /// Opens a second read transaction on the same generation, with its own connection.
    /// One request can then read on both at once. The two snapshots serve the same tree.
    /// History rows written between them may show in one only. Returns `None` for a
    /// pinned edit or when the store no longer holds the generation.
    ///
    /// # Errors
    /// Returns a storage error when the snapshot cannot be opened.
    pub fn second(&self) -> Result<Option<Self>, RiftError> {
        // A stage can publish a later edit under the very same id.
        if self.pinned_edit {
            return Ok(None);
        }
        let open = || -> rusqlite::Result<Option<Self>> {
            let db = snapshot(&self.path)?;
            let held = db
                .prepare(
                    "SELECT 1 FROM repo_generations WHERE id=?1
                     AND NOT EXISTS(SELECT 1 FROM repo_stages WHERE generation=?1)",
                )?
                .exists([self.generation])?;
            Ok(held.then(|| Self {
                generation: self.generation,
                pinned_edit: false,
                selection: Arc::clone(&self.selection),
                path: self.path.clone(),
                reader: Arc::new(Mutex::new(db)),
            }))
        };
        open().map_err(|error| storage_error(&self.path, "pin repository generation", error))
    }

    pub(crate) fn read<T>(
        &self,
        operation: &'static str,
        action: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, RiftError> {
        action(&self.reader.lock().unwrap_or_else(PoisonError::into_inner))
            .map_err(|error| storage_error(&self.path, operation, error))
    }
}

impl RepositoryView {
    /// Opens this checkout's current generation if it has the captured revision. The
    /// head selection establishes the read transaction used by every operation on the handle.
    ///
    /// # Errors
    /// Returns a storage error when the snapshot cannot be opened.
    pub fn pin_revision(
        &self,
        expected_revision: &str,
    ) -> Result<Option<RepositoryRead>, RiftError> {
        self.pin(false, |db| {
            db.query_row(
                "SELECT g.id FROM repo_views v JOIN repo_generations g ON g.id=v.generation
             WHERE v.scope=?1 AND v.registration=?2 AND g.revision=?3",
                params![self.scope.as_ref(), self.registration, expected_revision],
                |row| row.get(0),
            )
            .optional()
        })
    }

    /// An edit is searchable before the cold batches finish. Only this
    /// checkout, its policy and its exact edited revision may read it.
    pub(crate) fn pin_edit(&self, revision: &str) -> Result<Option<RepositoryRead>, RiftError> {
        self.pin(true, |db| {
            db.query_row(
                "SELECT s.generation FROM repo_stages s JOIN repo_generations g ON g.id=s.generation
                 WHERE g.scope=?1 AND s.registration=?2 AND s.edited=?3",
                params![self.scope.as_ref(), self.registration, revision],
                |row| row.get(0),
            )
            .optional()
        })
    }

    pub(crate) fn pin_generation(&self, id: i64) -> Result<RepositoryRead, RiftError> {
        self.pin(false, |db| {
            self.require_scope(db, id)?;
            Ok(Some(id))
        })?
        .ok_or_else(|| storage_error(&self.store.path, "pin generation", "missing generation"))
    }

    fn pin(
        &self,
        pinned_edit: bool,
        select: impl FnOnce(&Connection) -> rusqlite::Result<Option<i64>>,
    ) -> Result<Option<RepositoryRead>, RiftError> {
        let path = &self.store.path;
        let open = || -> rusqlite::Result<Option<RepositoryRead>> {
            let db = snapshot(path)?;
            Ok(select(&db)?.map(|generation| RepositoryRead {
                generation,
                pinned_edit,
                selection: Arc::clone(&self.selection),
                path: path.clone(),
                reader: Arc::new(Mutex::new(db)),
            }))
        };
        open().map_err(|error| storage_error(path, "pin repository generation", error))
    }
}

/// A read-only connection inside a read transaction. Its first read fixes the snapshot.
fn snapshot(path: &std::path::Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(WRITE_WAIT)?;
    db.pragma_update(None, "query_only", true)?;
    db.execute_batch("BEGIN DEFERRED")?;
    Ok(db)
}
