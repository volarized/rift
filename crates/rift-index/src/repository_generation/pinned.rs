use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use rift_error::RiftError;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};

use super::RepositoryView;
use crate::repository_content::{WRITE_WAIT, storage_error};

/// A read-only WAL snapshot shared by the lexical operations of one admitted request.
/// Dropping the last handle releases the read transaction and permits WAL truncation.
#[derive(Debug, Clone)]
pub struct RepositoryRead {
    generation: i64,
    path: PathBuf,
    reader: Arc<Mutex<Connection>>,
}

impl RepositoryRead {
    /// The repository-local generation selected inside this read transaction.
    #[must_use]
    pub const fn generation(&self) -> i64 {
        self.generation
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
        self.pin(|db| {
            db.query_row(
                "SELECT g.id FROM repo_views v JOIN repo_generations g ON g.id=v.generation
             WHERE v.scope=?1 AND v.registration=?2 AND g.revision=?3",
                params![self.scope, self.registration, expected_revision],
                |row| row.get(0),
            )
            .optional()
        })
    }

    pub(crate) fn pin_generation(&self, id: i64) -> Result<RepositoryRead, RiftError> {
        self.pin(|db| {
            self.require_scope(db, id)?;
            Ok(Some(id))
        })?
        .ok_or_else(|| storage_error(&self.store.path, "pin generation", "missing generation"))
    }

    fn pin(
        &self,
        select: impl FnOnce(&Connection) -> rusqlite::Result<Option<i64>>,
    ) -> Result<Option<RepositoryRead>, RiftError> {
        let path = &self.store.path;
        let open = || -> rusqlite::Result<Option<RepositoryRead>> {
            let db = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            db.busy_timeout(WRITE_WAIT)?;
            db.pragma_update(None, "query_only", true)?;
            db.execute_batch("BEGIN DEFERRED")?;
            Ok(select(&db)?.map(|generation| RepositoryRead {
                generation,
                path: path.clone(),
                reader: Arc::new(Mutex::new(db)),
            }))
        };
        open().map_err(|error| storage_error(path, "pin repository generation", error))
    }
}
