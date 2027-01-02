//! Completed comparisons beside the repository index.

use rift_protocol::configuration::StoredAnswers;
use rift_server::{CommitComparison, CommitPage};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension as _, params};
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

const LAYOUT: &[&str] = &[
    "CREATE TABLE answers (id INTEGER PRIMARY KEY, inputs BLOB NOT NULL UNIQUE, total INTEGER NOT NULL, metadata BLOB NOT NULL)",
    "CREATE TABLE changes (answer INTEGER NOT NULL REFERENCES answers(id) ON DELETE CASCADE, position INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY(answer, position)) WITHOUT ROWID",
];

fn private(path: &Path) -> io::Result<File> {
    let mut options = crate::election::server_file_options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let data = file.metadata()?;
    if !data.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if data.nlink() != 1 || data.uid() != nix::unistd::geteuid().as_raw() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if data.mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        // Windows inherits access rights from the state folder.
        let info = winapi_util::file::information(&file)?;
        if info.number_of_links() != 1
            || info.file_attributes() & u64::from(FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(file)
}

fn path(root: &Path, create: bool) -> Option<PathBuf> {
    let index = rift_index::WorkspaceContentCache::repository_database_path(root).ok()??;
    let directory = index.parent()?;
    if create {
        fs::create_dir_all(directory).ok()?;
    }
    let metadata = directory.symlink_metadata().ok()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return None;
        }
    }
    metadata.is_dir().then(|| directory.join("cache"))
}

fn database(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(std::time::Duration::ZERO)?;
    Ok(db)
}

fn files(path: &Path) -> io::Result<()> {
    for name in ["cache-journal", "cache-wal", "cache-shm", "cache"] {
        let file = path.with_file_name(name);
        if file.symlink_metadata().is_ok() {
            drop(private(&file)?);
        }
    }
    Ok(())
}

fn remove(path: &Path) -> io::Result<()> {
    files(path)?;
    if path.try_exists()? {
        // An external reader may be using the database without our file lock.
        if let Err(error) =
            database(path).and_then(|db| db.execute_batch("BEGIN EXCLUSIVE; ROLLBACK;"))
            && !matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            )
        {
            return Err(io::Error::other(error));
        }
    }
    for name in ["cache-journal", "cache-wal", "cache-shm", "cache"] {
        let file = path.with_file_name(name);
        if file.try_exists()? {
            drop(private(&file)?);
            fs::remove_file(file)?;
        }
    }
    Ok(())
}

/// Pruning cannot fail a history operation. A busy cache keeps the request
/// until the next reader or writer takes the lock.
pub(crate) fn prune(root: &Path) {
    if let Some(path) = path(root, false)
        && (path.exists() || path.with_extension("lock").exists())
        && private(&path.with_extension("prune")).is_ok()
    {
        let _ = Store::claim(path, 0);
    }
}

pub(crate) struct Store {
    path: PathBuf,
    limit: u64,
    pub(crate) generation: u64,
    lock: File,
}

impl Drop for Store {
    fn drop(&mut self) {
        // Prune may have arrived after the last check inside the transaction.
        if self.limit != 0
            && self.lock.unlock().is_ok()
            && self.path.with_extension("prune").exists()
        {
            let _ = Self::claim(self.path.clone(), 0);
        }
    }
}

impl Store {
    pub(crate) fn open(root: &Path, settings: StoredAnswers) -> Option<Self> {
        if !settings.enabled {
            return None;
        }
        Self::claim(path(root, true)?, settings.size.bytes()).ok()
    }

    fn claim(path: PathBuf, limit: u64) -> io::Result<Self> {
        let mut lock = private(&path.with_extension("lock"))?;
        lock.try_lock()?;
        let mut bytes = [0; 8];
        if lock.metadata()?.len() != 0 {
            lock.read_exact(&mut bytes)?;
        }
        let mut generation = u64::from_le_bytes(bytes);
        let pending = path.with_extension("prune");
        if pending.try_exists()? {
            generation = generation.wrapping_add(1);
            lock.rewind()?;
            lock.write_all(&generation.to_le_bytes())?;
            remove(&path)?;
            fs::remove_file(pending)?;
        }
        Ok(Self {
            path,
            limit,
            generation,
            lock,
        })
    }

    fn connect(&self) -> rusqlite::Result<Option<Connection>> {
        let db = database(&self.path)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA mmap_size=0; PRAGMA cache_size=-512;")?;
        let stored = db
            .prepare(rift_index::LAYOUT_OBJECTS)?
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if stored.is_empty() {
            db.execute_batch("PRAGMA auto_vacuum=FULL;")?;
            for statement in LAYOUT {
                db.execute(statement, [])?;
            }
        } else if stored.len() != LAYOUT.len()
            || rift_index::stale_layout_drops(&stored, LAYOUT).is_some()
        {
            return Ok(None);
        }
        Ok(Some(db))
    }

    fn access<T>(&self, work: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> Option<T> {
        // SQLite opens only an already-created private file.
        drop(private(&self.path).ok()?);
        files(&self.path).ok()?;
        let result = self
            .connect()
            .and_then(|db| db.map(|mut db| work(&mut db)).transpose());
        match result {
            Ok(Some(value)) => Some(value),
            Err(error)
                if !matches!(
                    error.sqlite_error_code(),
                    Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
                ) && !matches!(error, rusqlite::Error::InvalidQuery) =>
            {
                None
            }
            _ => {
                remove(&self.path).ok()?;
                None
            }
        }
    }

    pub(crate) fn read(&self, key: &[u8], page: &mut CommitPage, ended: &dyn Fn() -> bool) -> bool {
        const PAGE: &str = "SELECT position, body FROM changes
            WHERE answer = ?1 AND position >= ?2 ORDER BY position LIMIT ?3";
        self.access(|db| {
            self.trim(db, ended)?;
            let found = db
                .query_row(
                    "SELECT id, total, metadata FROM answers WHERE inputs = ?1",
                    [key],
                    |row| {
                        let bytes = row
                            .get_ref(2)?
                            .as_blob()
                            .map_err(|_| rusqlite::Error::InvalidQuery)?;
                        let (warnings, submodules): (_, [rift_history::RecordedSubmodules; 2]) =
                            serde_json::from_slice(bytes)
                                .map_err(|_| rusqlite::Error::InvalidQuery)?;
                        for (path, commit) in submodules.iter().flatten() {
                            if rift_core::ProjectPath::new(path.clone()).is_err()
                                || !rift_protocol::revision::is_commit_id(commit)
                            {
                                return Err(rusqlite::Error::InvalidQuery);
                            }
                        }
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            warnings,
                            submodules,
                        ))
                    },
                )
                .optional()?;
            let Some((id, total, warnings, submodules)) = found else {
                return Ok(false);
            };
            let invalid = || rusqlite::Error::InvalidQuery;
            let total = u64::try_from(total).map_err(|_| invalid())?;
            let offset = (page.pagination.offset() as u64).min(total);
            let expected = (total - offset).min(page.pagination.max_results);
            let mut query = db.prepare(PAGE)?;
            let mut rows =
                query.query(params![id, offset.cast_signed(), expected.cast_signed()])?;
            let mut changes = Vec::new();
            while let Some(row) = rows.next()? {
                if ended() {
                    return Ok(false);
                }
                if row.get::<_, i64>(0)? != (offset + changes.len() as u64).cast_signed() {
                    break;
                }
                let bytes = row.get_ref(1)?.as_blob().map_err(|_| invalid())?;
                changes.push(serde_json::from_slice(bytes).map_err(|_| invalid())?);
            }
            if expected != changes.len() as u64 {
                drop(rows);
                db.execute("DELETE FROM answers WHERE id = ?1", [id])?;
                return Ok(false);
            }
            page.pagination.total = total;
            page.changes = changes;
            page.warnings = warnings;
            page.submodules = submodules;
            Ok(true)
        })
        .unwrap_or(false)
    }

    pub(crate) fn write(
        &self,
        generation: u64,
        key: &[u8],
        answer: &CommitComparison,
        ended: &dyn Fn() -> bool,
    ) {
        if generation != self.generation || key.len() as u64 >= self.limit || ended() {
            return;
        }
        self.access(|db| {
            let mut buffer = Bounded {
                remaining: self.limit.saturating_sub(key.len() as u64),
                bytes: Vec::new(),
            };
            if serde_json::to_writer(&mut buffer, &(&answer.warnings, &answer.submodules)).is_err()
                || ended()
            {
                return Ok(());
            }
            let tx = db.transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO answers(inputs,total,metadata) VALUES (?1,?2,?3)",
                params![key, answer.changes.len().cast_signed(), buffer.bytes],
            )?;
            let id = tx.last_insert_rowid();
            let mut insert = tx.prepare("INSERT INTO changes VALUES (?1,?2,?3)")?;
            for (position, change) in answer.changes.iter().enumerate() {
                buffer.bytes.clear();
                if ended() || serde_json::to_writer(&mut buffer, change).is_err() {
                    return Ok(());
                }
                insert.execute(params![id, position.cast_signed(), buffer.bytes])?;
            }
            drop(insert);
            self.trim(&tx, ended)?;
            if !ended() && !self.path.with_extension("prune").exists() {
                tx.commit()?;
            }
            Ok(())
        });
    }

    fn trim(&self, db: &Connection, ended: &dyn Fn() -> bool) -> rusqlite::Result<()> {
        const OCCUPIED: &str = "SELECT (page_count - freelist_count) * page_size FROM pragma_page_count, pragma_freelist_count, pragma_page_size";
        while !ended()
            && db.query_row(OCCUPIED, [], |row| row.get::<_, i64>(0))? > self.limit.cast_signed()
        {
            if db.execute(
                "DELETE FROM answers WHERE id=(SELECT min(id) FROM answers)",
                [],
            )? == 0
            {
                break;
            }
        }
        Ok(())
    }
}

struct Bounded {
    remaining: u64,
    bytes: Vec<u8>,
}
impl io::Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len() as u64)
            .ok_or(io::ErrorKind::FileTooLarge)?;
        self.bytes.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::change::{ChangeSelection, ContributionChange};
    use rift_protocol::configuration::ByteSize;
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn answer(count: usize) -> CommitComparison {
        let change: ContributionChange = serde_json::from_value(serde_json::json!({
            "kind": "added",
            "after": {"source":"rift://source?namespace=local&path=lib.rs#0-12"}
        }))
        .expect("declaration");
        CommitComparison {
            changes: vec![change; count],
            complete: true,
            submodules: Default::default(),
            warnings: vec![],
        }
    }

    #[test]
    fn stored_answers_require_a_repository() -> TestResult {
        let root = tempfile::tempdir()?;
        assert!(Store::open(root.path(), StoredAnswers::default()).is_none());
        rift_history::fixture::init(root.path());
        let store = Store::open(root.path(), StoredAnswers::default()).ok_or("cache")?;
        assert_eq!(
            store.path,
            root.path().canonicalize()?.join(".git/.rift/cache")
        );
        Ok(())
    }

    #[test]
    fn stored_answers_keep_the_newest_pages_and_rebuild_a_damaged_row() -> TestResult {
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        let settings = StoredAnswers {
            enabled: true,
            size: ByteSize::from_bytes(1 << 20),
        };
        let store = Store::open(root.path(), settings).ok_or("cache")?;
        let mut answer = answer(3000);
        answer.submodules[0].insert("vendor/child".to_owned(), "a".repeat(40));
        answer.submodules[1].insert("vendor/child".to_owned(), "b".repeat(40));
        let read = |key: &[u8], page| -> Result<bool, rift_error::RiftError> {
            let mut selected = CommitPage::change(&ChangeSelection {
                page,
                max_results: Some(1),
                ..Default::default()
            })?;
            let hit = store.read(key, &mut selected, &|| false);
            if hit {
                assert_eq!(selected.submodules, answer.submodules);
            }
            Ok(hit)
        };
        Connection::open(&store.path)?.execute("CREATE TABLE answers (other TEXT)", [])?;
        assert!(!read(b"old", 1)?);
        for key in ["one", "two", "three", "four"] {
            store.write(store.generation, key.as_bytes(), &answer, &|| false);
        }
        assert!(store.path.metadata()?.len() <= settings.size.bytes());
        assert!(!read(b"one", 1)?);
        assert!(read(b"four", 1)?);
        Connection::open(&store.path)?
            .execute("UPDATE changes SET body=x'ff' WHERE position=1", [])?;
        assert!(read(b"four", 1)?);
        assert!(!read(b"four", 2)?);
        store.write(store.generation, b"four", &answer, &|| false);
        assert!(read(b"four", 2)?);
        Connection::open(&store.path)?.execute("DELETE FROM changes WHERE position=0", [])?;
        assert!(!read(b"four", 1)?, "position one cannot fill position zero");
        assert!(!read(b"four", 2)?, "the damaged entry was discarded");
        let mut budget = Bounded {
            remaining: 4,
            bytes: Vec::new(),
        };
        assert!(serde_json::to_writer(&mut budget, &answer.changes).is_err());
        assert!(budget.bytes.len() <= 4);
        Ok(())
    }

    #[tokio::test]
    async fn served_prune_clears_stored_comparisons() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(&root, "beacon");
        let open = || Store::open(&root, StoredAnswers::default()).ok_or("cache");
        let store = open()?;
        let generation = store.generation;
        let mut page = CommitPage::change(&ChangeSelection::default())?;
        store.write(generation, b"pair", &answer(1), &|| false);
        assert!(store.read(b"pair", &mut page, &|| false));
        drop(store);
        let lanes = crate::blocking::WorkerLanes::isolated(1);
        crate::index_management::prune_served(
            &lanes.read,
            std::sync::Arc::new(crate::storage::WorkspaceIdentity::open(&root)?),
            tokio_util::sync::CancellationToken::new(),
            crate::index_prune::PruneJob::for_test(),
        )
        .await?;
        let store = open()?;
        assert_ne!(store.generation, generation);
        assert!(!store.read(b"pair", &mut page, &|| false));
        Ok(())
    }

    #[test]
    fn stored_answers_prune_survives_contention_and_rejects_earlier_writes() -> TestResult {
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        let open = || Store::open(root.path(), StoredAnswers::default());
        let held = open().ok_or("owner")?;
        let generation = held.generation;
        held.write(generation, b"one", &answer(2), &|| false);
        let other = Connection::open(&held.path)?;
        other.execute_batch("BEGIN EXCLUSIVE")?;
        let mut page = CommitPage::change(&ChangeSelection::default())?;
        assert!(!held.read(b"one", &mut page, &|| false));
        held.write(generation, b"two", &answer(2), &|| false);
        assert!(open().is_none());
        prune(root.path());
        drop(held);
        assert!(open().is_none());
        other.execute_batch("ROLLBACK")?;
        assert_eq!(
            other.query_row("SELECT count(*) FROM answers", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        drop(other);
        let current = open().ok_or("next owner")?;
        assert_ne!(generation, current.generation);
        current.write(generation, b"one", &answer(2), &|| false);
        assert!(!current.read(b"one", &mut page, &|| false));
        Ok(())
    }

    #[test]
    fn stored_answers_writer_finishes_a_concurrent_prune() -> TestResult {
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        let store = Store::open(root.path(), StoredAnswers::default()).ok_or("cache")?;
        let path = store.path.clone();
        let during_write = || {
            if path.exists() {
                prune(root.path());
            }
            false
        };
        store.write(store.generation, b"old", &answer(1), &during_write);
        let db = Connection::open(&path)?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM answers", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        drop(db);
        drop(store);
        assert!(!path.try_exists()?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn stored_answers_only_access_private_regular_files() -> TestResult {
        use std::os::unix::fs::{MetadataExt as _, symlink};
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        let store = Store::open(root.path(), StoredAnswers::default()).ok_or("cache")?;
        store.write(store.generation, b"key", &answer(1), &|| false);
        assert_eq!(store.path.metadata()?.mode() & 0o777, 0o600);
        fs::remove_file(&store.path)?;
        let other = root.path().join("other");
        fs::write(&other, "kept")?;
        for link in [false, true] {
            if link {
                symlink(&other, &store.path)?;
            } else {
                fs::hard_link(&other, &store.path)?;
            }
            store.write(store.generation, b"key", &answer(1), &|| false);
            assert_eq!(fs::read_to_string(&other)?, "kept");
            assert!(store.path.symlink_metadata().is_ok());
            fs::remove_file(&store.path)?;
        }
        Ok(())
    }
}
