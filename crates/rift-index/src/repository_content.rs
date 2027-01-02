//! Provider syntax facts shared by every checkout of one Git repository.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use rift_core::{FileKey, database_open_lock_path, open_database_lock_file};
use rift_error::RiftError;
use rift_syntax::{SYNTAX_FACTS_BYTES_MAX, SyntaxFacts, SyntaxLimits, SyntaxProvider};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension as _, Transaction, TransactionBehavior, params,
};

use crate::DatabaseName;

const BATCH_FILES: usize = 8;
const WAL_BYTES_TARGET: i64 = 64 * 1024 * 1024;
/// Bytes of committed pages in the write-ahead log from which a pause between writes carries
/// them over into the database file.
const CARRY_OVER_BYTES_MIN: i64 = 4 * 1024 * 1024;
pub(crate) const WRITE_WAIT: Duration = Duration::from_millis(50);
// The SQLite wait for schema writes. Database openers queue on the companion file first.
const OPEN_WAIT: Duration = Duration::from_secs(1);

type Key = Vec<u8>;

/// How the key of a row begins whose file is named by its path and stat record.
const SAVED_FILE: &[u8] = br#"[{"Captured":{"path":["#;

/// The bounds between which the keys of every save of one file lie: those that begin as `key`
/// does up to the stat record. `None` for a key that names its file by a Git blob, which
/// other paths, checkouts and commits share.
fn saves_of(key: &[u8]) -> Option<(Key, Key)> {
    const STAT: &[u8] = br#"],"identity":{"Stat":"#;
    let path = key.strip_prefix(SAVED_FILE)?;
    let end = path.iter().position(|byte| *byte == b']')?;
    path[end..]
        .starts_with(STAT)
        .then(|| starting_with(&key[..SAVED_FILE.len() + end + STAT.len()]))
}

/// The bounds between which every key lies that begins with `prefix`. A key is JSON, so none
/// holds the byte that ends the upper one.
fn starting_with(prefix: &[u8]) -> (Key, Key) {
    (prefix.to_vec(), [prefix, &[u8::MAX]].concat())
}

/// The file `key` names, with its stat record or blob.
fn named_file(key: &[u8]) -> Option<FileKey> {
    type Rest = serde::de::IgnoredAny;
    serde_json::from_slice::<(FileKey, Rest, Rest, Rest, Rest)>(key)
        .ok()
        .map(|(file, ..)| file)
}

/// The keys stored between `bounds`, read from the table's own order.
fn stored_keys(db: &Connection, (first, last): &(Key, Key)) -> rusqlite::Result<Vec<Key>> {
    db.prepare_cached("SELECT inputs FROM source_syntax WHERE inputs>=?1 AND inputs<?2")?
        .query_map(params![first, last], |row| row.get(0))?
        .collect()
}

/// Build identity of one analyzer. Syntax facts and generation scopes carry the revision
/// that wrote them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnalyzerRevision(String);

impl AnalyzerRevision {
    /// The analyzer revision of this binary.
    pub(crate) fn current() -> Self {
        Self(rift_analysis::analyzer_revision().0)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug)]
pub(crate) struct RepositoryContent {
    pub(crate) path: PathBuf,
    pub(crate) analyzer: AnalyzerRevision,
    pub(crate) reader: Mutex<Connection>,
    pending: Mutex<BTreeMap<Key, Weak<SyntaxFacts>>>,
    /// The database file's in-process write turn, [`rift_core::write_turn`], which the
    /// workspace database and the history store of the same file take too: every write
    /// transaction here begins inside it. The writers here run on `spawn_blocking` and pool
    /// threads, off the async runtime, and take it with `blocking_lock`.
    pub(crate) writer: Arc<tokio::sync::Mutex<()>>,
    syntax_flush: Mutex<()>,
    pub(crate) folds: crate::compaction::Folds,
    scheduled: AtomicBool,
    /// Set once a write of this handle commits; that write retired other analyzer revisions.
    retired: AtomicBool,
}

impl RepositoryContent {
    pub(crate) fn path(common_directory: &Path) -> PathBuf {
        DatabaseName::Index.path(&common_directory.join(rift_core::constants::RIFT_STATE_DIRECTORY))
    }

    pub(crate) fn open(path: PathBuf) -> Result<Self, RiftError> {
        Self::open_checked(
            path,
            #[cfg(test)]
            |_| {},
        )
    }

    fn open_checked(
        path: PathBuf,
        #[cfg(test)] before_sqlite: impl FnOnce(&Path),
    ) -> Result<Self, RiftError> {
        let opened = || -> Result<_, Box<dyn std::error::Error + Send + Sync>> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let open_lock = open_database_lock_file(&database_open_lock_path(&path))?;
            open_lock.lock()?;
            #[cfg(test)]
            before_sqlite(&path);
            let writer = rift_core::write_turn(&path);
            let mut connection = open_connection(&path, true)?;
            // A file that holds every table already is only read. Otherwise the tables are
            // written inside the file's write turn, so the open waits for the history store
            // or a publication writing the file instead of failing busy past OPEN_WAIT, and
            // one immediate transaction takes the write lock once for every statement.
            if !holds_schema(&connection)? {
                let waiting = crate::compaction::Waiting::new(&writer);
                let _turn = writer.blocking_lock();
                drop(waiting);
                let schema =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                create_schema(&schema)?;
                schema.commit()?;
            }
            // The kept reader answers syntax lookups and waits only as long as a write.
            connection.busy_timeout(WRITE_WAIT)?;
            connection.pragma_update(None, "query_only", true)?;
            Ok((connection, writer))
        };
        let (reader, writer) = opened().map_err(|source| storage_error(&path, "open", source))?;
        Ok(Self {
            writer,
            path,
            analyzer: AnalyzerRevision::current(),
            reader: Mutex::new(reader),
            pending: Mutex::default(),
            syntax_flush: Mutex::default(),
            folds: crate::compaction::Folds::default(),
            scheduled: AtomicBool::default(),
            retired: AtomicBool::default(),
        })
    }

    /// The same store under another analyzer revision.
    #[cfg(test)]
    pub(crate) fn open_as(path: PathBuf, analyzer: &str) -> Result<Self, RiftError> {
        Ok(Self {
            analyzer: AnalyzerRevision(analyzer.to_owned()),
            ..Self::open(path)?
        })
    }

    /// Runs in the transaction of this handle's first write, before that write. When rows of
    /// another analyzer revision remain, or generations no revision registered, deletes them
    /// with the syntax facts of every other revision, so the write reuses their pages instead
    /// of growing the file.
    ///
    /// Later writes of the handle skip it: a server of another revision that keeps running
    /// writes its scope again, and retiring it on every write would make both servers
    /// write full seeds in turn. The next handle or `rift index compact` retires such a scope.
    pub(crate) fn retire_other_analyzers(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        if self.retired.load(Ordering::Acquire) || !foreign_rows(tx, &self.analyzer)? {
            return Ok(());
        }
        retire(tx, &self.analyzer)?;
        crate::repository_generation::release_unreferenced(tx)
    }

    /// Records that a write of this handle committed, with the retirement it ran.
    pub(crate) fn committed(&self) {
        self.retired.store(true, Ordering::Release);
    }

    fn key(
        &self,
        identity: &FileKey,
        (limits, path_mode): (SyntaxLimits, u8),
        provider: &dyn SyntaxProvider,
    ) -> Option<Key> {
        serde_json::to_vec(&(
            identity,
            self.analyzer.as_str(),
            path_mode,
            limits,
            provider.language().identity_segment(),
        ))
        .ok()
    }

    pub(crate) fn restore(
        &self,
        identity: &FileKey,
        (source, file_key): (&str, FileKey),
        context: (SyntaxLimits, u8),
        provider: &dyn SyntaxProvider,
    ) -> Option<Arc<SyntaxFacts>> {
        let key = self.key(identity, context, provider)?;
        let bytes_max = i64::try_from(zstd::compress_bound(SYNTAX_FACTS_BYTES_MAX)).ok()?;
        let bytes: Option<Vec<u8>> = self
            .reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepare_cached(
                "SELECT facts_zstd FROM source_syntax WHERE inputs = ?1 AND length(facts_zstd) <= ?2",
            )
            .and_then(|mut read| {
                read.query_row(params![key, bytes_max], |row| row.get(0))
                    .optional()
            })
            .ok()?;
        let decoded = zstd::bulk::decompress(&bytes?, SYNTAX_FACTS_BYTES_MAX).ok()?;
        let facts = SyntaxFacts::decode(source, file_key, context.0, &decoded).ok()?;
        (facts.language() == provider.language()
            && facts.origin() == rift_syntax::SyntaxOrigin::Provider)
            .then(|| Arc::new(facts))
    }

    /// Whether the store keeps bytes other than `bytes` under `key`. Reads one row.
    pub(crate) fn stores_other_bytes(&self, key: &FileKey, bytes: &[u8]) -> bool {
        let Ok(key) = serde_json::to_string(key) else {
            return false;
        };
        self.reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepare_cached("SELECT bytes FROM repo_payloads WHERE source_key = ?1")
            .and_then(|mut read| {
                read.query_row([key], |row| Ok(row.get_ref(0)?.as_blob()? != bytes))
                    .optional()
            })
            .ok()
            .flatten()
            .unwrap_or(false)
    }

    /// Whether the table holds the facts [`Self::restore`] would answer for `identity`,
    /// without reading or decoding them.
    pub(crate) fn holds(
        &self,
        identity: &FileKey,
        context: (SyntaxLimits, u8),
        provider: &dyn SyntaxProvider,
    ) -> bool {
        let Some(key) = self.key(identity, context, provider) else {
            return false;
        };
        let Ok(bytes_max) = i64::try_from(zstd::compress_bound(SYNTAX_FACTS_BYTES_MAX)) else {
            return false;
        };
        self.reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepare_cached(
                "SELECT 1 FROM source_syntax WHERE inputs = ?1 AND length(facts_zstd) <= ?2",
            )
            .and_then(|mut read| read.exists(params![key, bytes_max]))
            .unwrap_or(false)
    }

    /// The key of the seed of the default branch `head` over a window of `commits_max`
    /// commits under `policy`: one row that stands for every row that seed writes.
    fn seed_key(&self, head: &str, commits_max: usize, policy: &str) -> Option<Key> {
        serde_json::to_vec(&("seed", self.analyzer.as_str(), head, commits_max, policy)).ok()
    }

    /// Whether the seed of `head` under `policy` finished before: its facts are in the
    /// table, whichever checkout wrote them.
    pub(crate) fn seeded(&self, head: &str, commits_max: usize, policy: &str) -> bool {
        let Some(key) = self.seed_key(head, commits_max, policy) else {
            return false;
        };
        self.reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepare_cached("SELECT 1 FROM source_syntax WHERE inputs = ?1")
            .and_then(|mut read| read.exists([&key]))
            .unwrap_or(false)
    }

    /// Records that the seed of `head` under `policy` finished, after its facts were
    /// flushed. The row carries the analyzer revision, so the retirement of a revision
    /// retires its seeds with its facts.
    pub(crate) fn mark_seeded(
        &self,
        head: &str,
        commits_max: usize,
        policy: &str,
    ) -> Result<(), RiftError> {
        let Some(key) = self.seed_key(head, commits_max, policy) else {
            return Ok(());
        };
        let write = || -> rusqlite::Result<()> {
            let mut connection = open_connection(&self.path, false)?;
            let _turn = self.writer.blocking_lock();
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            self.retire_other_analyzers(&transaction)?;
            transaction.prepare_cached(
                "INSERT OR IGNORE INTO source_syntax(inputs, analyzer, facts_zstd) VALUES (?1, ?2, x'')",
            )?
            .execute(params![key, self.analyzer.as_str()])?;
            transaction.commit()?;
            self.committed();
            Ok(())
        };
        write().map_err(|source| storage_error(&self.path, "write seed record", source))
    }

    pub(crate) fn schedule_flush(self: &Arc<Self>) {
        if self.scheduled.swap(true, Ordering::AcqRel) {
            return;
        }
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            loop {
                let result = store.flush();
                store.scheduled.store(false, Ordering::Release);
                if let Err(error) = result {
                    rift_tracing::warn!(
                        component = "storage",
                        operation = "index.repository.flush",
                        error = %error,
                        "the repository index could not save syntax facts"
                    );
                    break;
                }
                if store
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty()
                    || store.scheduled.swap(true, Ordering::AcqRel)
                {
                    break;
                }
            }
        });
    }

    pub(crate) fn remember(
        &self,
        identity: &FileKey,
        context: (SyntaxLimits, u8),
        provider: &dyn SyntaxProvider,
        facts: &Arc<SyntaxFacts>,
        entries_max: usize,
        reused: bool,
    ) {
        let Some(key) = self.key(identity, context, provider) else {
            return;
        };
        if reused
            && self
                .reader
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .prepare_cached("SELECT 1 FROM source_syntax WHERE inputs = ?1")
                .and_then(|mut read| read.exists([&key]))
                .unwrap_or(false)
        {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        // The facts of an earlier save that still wait are not written any more.
        if let Some((first, last)) = saves_of(&key) {
            let replaced = pending
                .range(first..last)
                .filter(|(held, _)| named_file(held).as_ref() != Some(identity))
                .map(|(held, _)| held.clone())
                .collect::<Vec<_>>();
            for held in replaced {
                pending.remove(&held);
            }
        }
        if pending.len() < entries_max || pending.contains_key(&key) {
            pending.insert(key, Arc::downgrade(facts));
        }
    }

    pub(crate) fn flush(&self) -> Result<(), RiftError> {
        let _flush = self
            .syntax_flush
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let pending_count = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        if pending_count == 0 {
            return Ok(());
        }
        let write = || -> rusqlite::Result<()> {
            let mut connection = open_connection(&self.path, false)?;
            for _ in 0..pending_count.div_ceil(BATCH_FILES) {
                let batch = self
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .take(BATCH_FILES)
                    .map(|(key, facts)| (key.clone(), Weak::clone(facts)))
                    .collect::<Vec<_>>();
                let encoded = batch
                    .iter()
                    .filter_map(|(key, facts)| {
                        let plain = facts.upgrade()?.encode().ok()?;
                        Some(compress(&plain).map(|frame| (key, frame)))
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let stored = encoded.iter().map(|(key, _)| *key).collect::<Vec<_>>();
                if !encoded.is_empty() {
                    // Only the database write competes with generation publication.
                    let _turn = self.writer.blocking_lock();
                    // Retirement reads before it writes, so the transaction takes the write
                    // lock at its start, where the busy handler can wait for it.
                    let transaction =
                        connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    self.retire_other_analyzers(&transaction)?;
                    {
                        let mut insert = transaction.prepare_cached(
                            "INSERT INTO source_syntax(inputs, analyzer, facts_zstd) VALUES (?1, ?2, ?3)
                             ON CONFLICT(inputs) DO UPDATE SET facts_zstd = excluded.facts_zstd
                             WHERE source_syntax.facts_zstd != excluded.facts_zstd",
                        )?;
                        for (key, bytes) in encoded {
                            insert.execute(params![key, self.analyzer.as_str(), bytes])?;
                        }
                    }
                    transaction.commit()?;
                    self.committed();
                }
                let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
                for (key, facts) in &batch {
                    if pending
                        .get(key)
                        .is_some_and(|queued| Weak::ptr_eq(queued, facts))
                    {
                        pending.remove(key);
                    }
                }
                drop(pending);
                // The new facts are committed. Rows that stay cost space alone, and the next
                // save of the file deletes them, so no caller fails for them.
                if let Err(error) = self.release_earlier_saves(&mut connection, &stored) {
                    rift_tracing::warn!(
                        component = "storage",
                        operation = "index.repository.release",
                        %error,
                        "the repository index kept the syntax facts of earlier saves"
                    );
                }
            }
            Ok(())
        };
        write().map_err(|source| storage_error(&self.path, "write syntax facts", source))
    }

    /// Deletes the facts of the earlier saves of the files `stored` names, whose newer facts
    /// are committed. A file that has an earlier stat record again is parsed again. A key
    /// that names a Git blob releases nothing.
    ///
    /// The rows are found without the write turn. One transaction deletes at most
    /// [`BATCH_FILES`] of them, so a publication waits behind that many rows.
    fn release_earlier_saves(&self, db: &mut Connection, stored: &[&Key]) -> rusqlite::Result<()> {
        let mut earlier = Vec::new();
        for key in stored {
            let Some(saves) = saves_of(key) else {
                continue;
            };
            let file = named_file(key);
            let saves = stored_keys(db, &saves)?;
            earlier.extend(saves.into_iter().filter(|held| named_file(held) != file));
        }
        for group in earlier.chunks(BATCH_FILES) {
            let _turn = self.writer.blocking_lock();
            let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            {
                let mut release =
                    transaction.prepare_cached("DELETE FROM source_syntax WHERE inputs=?1")?;
                for key in group {
                    release.execute([key])?;
                }
            }
            transaction.commit()?;
        }
        Ok(())
    }

    pub(crate) fn prune(
        path: &Path,
        common: &Path,
        action: &dyn Fn(&'static str, Option<(usize, usize)>),
    ) -> rusqlite::Result<()> {
        let Some(step) = crate::compaction::run(path, |db| {
            crate::repository_generation::prune_checkouts(db, common, &|step| action(step, None))
        })?
        else {
            return Ok(());
        };
        crate::repository_lexical::prune(path, step, action)?;
        crate::compaction::run(path, release_unheld_saves)?;
        action("freeing disk space", None);
        reclaim_after_prune(path, &|done, total| {
            action("freeing disk space", Some((done, total)));
        })?;
        crate::compaction::checkpoint(path)?;
        Ok(())
    }

    pub(crate) fn compact(
        path: &Path,
        common_directory: &Path,
        progress: &dyn Fn(rift_protocol::lock::IndexCompactStep),
    ) -> Result<(), RiftError> {
        let indexed = crate::compaction::run(path, |connection| {
            // History can be the only user of the file. Creating the repository
            // and search tables just to compact them would grow an empty index.
            let indexed: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table'
                    AND (name='source_syntax' OR name GLOB 'repo_*'))",
                [],
                |row| row.get(0),
            )?;
            if !indexed {
                return Ok(false);
            }
            if !holds_schema(connection)? {
                let schema =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                create_schema(&schema)?;
                schema.commit()?;
            }
            crate::repository_generation::compact(connection, (path, common_directory), |tx| {
                retire(tx, &AnalyzerRevision::current())
            })?;
            Ok(true)
        })
        .map_err(|source| storage_error(path, "compact generations", source))?;
        if indexed {
            crate::repository_lexical::optimize(path, progress)
                .map_err(|source| storage_error(path, "compact search tables", source))?;
            crate::compaction::run(path, release_unheld_saves)
                .map_err(|source| storage_error(path, "compact syntax facts", source))?;
        }
        crate::compaction::run(path, |db| {
            if !indexed
                && db.pragma_query_value(None, "freelist_count", |row| row.get::<_, i64>(0))? == 0
            {
                return Ok(());
            }
            reclaim_free_pages(db)
        })
        .map_err(|source| storage_error(path, "reclaim free pages", source))?;
        if crate::compaction::checkpoint(path)
            .map_err(|source| storage_error(path, "compact", source))?
        {
            rift_tracing::debug!(
                component = "index",
                operation = "repository.compact.checkpoint",
                "generation compaction committed; WAL pages remain in use"
            );
        }
        Ok(())
    }
}

const SYNTAX_LAYOUT: &[&str] = &[
    "CREATE TABLE source_syntax (inputs BLOB PRIMARY KEY, analyzer TEXT NOT NULL, facts_zstd BLOB NOT NULL) WITHOUT ROWID",
    "CREATE INDEX source_syntax_analyzer ON source_syntax(analyzer)",
];

/// Rebuilds stale syntax rows and initializes the generation tables.
fn create_schema(db: &Connection) -> rusqlite::Result<()> {
    let stored = db
        .prepare(crate::database::LAYOUT_OBJECTS)?
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<(String, String, String, String)>>>()?;
    if let Some(drops) = crate::database::stale_layout_drops(&stored, SYNTAX_LAYOUT) {
        for drop in drops {
            db.execute(&drop, [])?;
        }
        for statement in SYNTAX_LAYOUT {
            db.execute(statement, [])?;
        }
    }
    crate::repository_generation::initialize(db)
}

/// Every schema object `db` holds, by type, name and the statement `SQLite` stored for it.
fn schema_objects(db: &Connection) -> rusqlite::Result<BTreeSet<(String, String, Option<String>)>> {
    db.prepare("SELECT type, name, sql FROM sqlite_schema")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect()
}

/// Whether `db` holds every object [`create_schema`] makes, each with the statement it is
/// made by: the objects an in-memory database holds after it, read from `db` without a
/// write. An object of an earlier layout differs in its statement, so the open takes the
/// write turn and [`create_schema`] drops and rebuilds that layout.
fn holds_schema(db: &Connection) -> rusqlite::Result<bool> {
    let expected = Connection::open_in_memory()?;
    create_schema(&expected)?;
    Ok(schema_objects(&expected)?.is_subset(&schema_objects(db)?))
}

/// Whether rows of another analyzer revision remain: syntax facts it saved, or a generation
/// whose scope `analyzer` did not register.
pub(crate) fn foreign_rows(db: &Connection, analyzer: &AnalyzerRevision) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM source_syntax WHERE analyzer<?1)
            OR EXISTS(SELECT 1 FROM source_syntax WHERE analyzer>?1)
            OR EXISTS(SELECT 1 FROM repo_generations
                WHERE scope NOT IN (SELECT scope FROM repo_scopes WHERE analyzer=?1))",
        [analyzer.as_str()],
        |row| row.get(0),
    )
}

/// Deletes the syntax facts and generation scopes of every analyzer revision but `analyzer`.
pub(crate) fn retire(tx: &Transaction<'_>, analyzer: &AnalyzerRevision) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM source_syntax WHERE analyzer<?1 OR analyzer>?1",
        [analyzer.as_str()],
    )?;
    crate::repository_generation::retire(tx, analyzer.as_str())
}

/// Deletes the syntax facts of saved files no stored generation holds: earlier saves, and
/// files that were deleted or renamed, or whose checkout is gone. A file whose facts are
/// missing is parsed again. Rows named by a Git blob stay, as other commits use them.
fn release_unheld_saves(db: &mut Connection) -> rusqlite::Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    {
        let mut held = tx.prepare("SELECT 1 FROM repo_payloads WHERE source_key=?1")?;
        let mut release = tx.prepare("DELETE FROM source_syntax WHERE inputs=?1")?;
        for key in stored_keys(&tx, &starting_with(SAVED_FILE))? {
            let file = named_file(&key).and_then(|file| serde_json::to_string(&file).ok());
            if !held.exists([file])? {
                release.execute([key])?;
            }
        }
    }
    tx.commit()
}

/// `PRAGMA auto_vacuum` value of a file that records the page back-pointers incremental
/// vacuum needs.
const AUTO_VACUUM_INCREMENTAL: i64 = 2;

fn reclaim_after_prune(path: &Path, progress: &dyn Fn(usize, usize)) -> rusqlite::Result<()> {
    // Keep less than 1 MiB of free pages for the next update. Above that, return
    // the space in batches of at most 512 pages, releasing the write turn each time.
    let pages = crate::compaction::run(path, |db| {
        let free: u32 = db.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        let size: u32 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
        if u64::from(free) * u64::from(size) < 1024 * 1024 {
            return Ok(0);
        }
        let mode: i64 = db.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        if mode != AUTO_VACUUM_INCREMENTAL {
            reclaim_free_pages(db)?;
            return Ok(0);
        }
        Ok(free)
    })?;
    let mut done = 0;
    for _ in 0..pages.div_ceil(512) {
        let released = crate::compaction::run(path, |db| {
            let mut statement = db.prepare("PRAGMA incremental_vacuum(512)")?;
            let mut count = 0;
            let mut rows = statement.query([])?;
            while rows.next()?.is_some() {
                count += 1;
            }
            Ok(count)
        })?;
        done += released;
        progress(done, pages as usize);
        if released < 512 {
            break;
        }
    }
    Ok(())
}

// Compaction deletes rows, which leaves their pages on the freelist inside the file. An
// incremental-vacuum file truncates them in place. A file created before that mode is
// rebuilt once by `VACUUM`, which also records the mode, so later compactions only truncate.
fn reclaim_free_pages(connection: &Connection) -> rusqlite::Result<()> {
    let mode: i64 = connection.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
    if mode == AUTO_VACUUM_INCREMENTAL {
        // The pragma frees one page per step, so the statement runs until it is done.
        let mut statement = connection.prepare("PRAGMA incremental_vacuum")?;
        let mut steps = statement.query([])?;
        while steps.next()?.is_some() {}
        Ok(())
    } else {
        connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        connection.execute_batch("VACUUM")
    }
}

/// When creating a database, the caller holds its open lock through schema preparation.
pub(crate) fn open_connection(path: &Path, create: bool) -> rusqlite::Result<Connection> {
    let wait = if create { OPEN_WAIT } else { WRITE_WAIT };
    open_connection_with_wait(path, create, wait)
}

pub(crate) fn open_connection_with_wait(
    path: &Path,
    create: bool,
    wait: Duration,
) -> rusqlite::Result<Connection> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let connection = Connection::open_with_flags(path, flags)?;
    // The workspace database shares this file and leaves the write-ahead log for the next
    // open; a closing connection here must not checkpoint and sync it either.
    connection.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )?;
    connection.busy_timeout(wait)?;
    if create {
        // The mode takes effect only while the file has no tables; an existing file keeps
        // its mode until compaction rebuilds it.
        connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        let mode: String = connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        if mode != "wal" {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    let page_size: i64 = connection.pragma_query_value(None, "page_size", |row| row.get(0))?;
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    // Keep typical edit transactions below the automatic checkpoint threshold.
    connection.pragma_update(
        None,
        "wal_autocheckpoint",
        (WAL_BYTES_TARGET / page_size).max(1),
    )?;
    connection.pragma_update(None, "journal_size_limit", WAL_BYTES_TARGET)?;
    Ok(connection)
}

/// Carries the committed pages in the write-ahead log of the database at `path` over into its
/// file, once [`CARRY_OVER_BYTES_MIN`] of them wait. The next write then starts the log again
/// from its beginning, so commits stay below the threshold at which they carry it over.
///
/// It runs beside the file's writers and readers. A passive checkpoint takes neither the
/// database's write lock nor the file's write turn, and calls no busy handler. It leaves the
/// pages a reader's older snapshot needs for a later call, and all of them to another
/// connection that carries them over.
#[rift_tracing::timed("index.repository_log_carry_over", component = "index")]
pub(crate) fn carry_log_over(path: &Path) -> Result<(), RiftError> {
    let carry = || -> rusqlite::Result<()> {
        let connection = open_connection(path, false)?;
        let checkpoint = |mode: &str| {
            connection.query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |row| {
                Ok(row.get::<_, i64>(1)? - row.get::<_, i64>(2)?)
            })
        };
        let waiting = checkpoint("NOOP")?;
        let page_size: i64 = connection.pragma_query_value(None, "page_size", |row| row.get(0))?;
        if waiting * page_size >= CARRY_OVER_BYTES_MIN {
            checkpoint("PASSIVE")?;
        }
        Ok(())
    };
    carry().map_err(|source| storage_error(path, "carry the log over", source))
}

/// Store one independently readable frame per file. The bulk encoder reserves
/// the input bound, so release its spare capacity before queuing the batch.
pub(crate) fn compress(plain: &[u8]) -> rusqlite::Result<Box<[u8]>> {
    zstd::bulk::compress(plain, 1)
        .map(Vec::into_boxed_slice)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

pub(crate) fn storage_error(
    path: &Path,
    operation: &'static str,
    source: impl std::fmt::Display,
) -> RiftError {
    rift_error::errors::index::database_failed()
        .database("index")
        .path(path)
        .source(std::io::Error::other(format!("{operation}: {source}")))
        .error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_core::ProjectPath;
    use rift_syntax::SyntaxSource;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    // The store opens with `SQLITE_OPEN_NOFOLLOW`, so each test names its database through
    // the canonical temporary directory: on macOS that directory sits behind a link.

    fn analyzed(
        source: &str,
        id: u8,
    ) -> Result<(FileKey, Arc<SyntaxFacts>), Box<dyn std::error::Error>> {
        let provider =
            rift_syntax::registry::provider_for_extension("rs").ok_or("Rust provider")?;
        let path = ProjectPath::new("lib.rs")?;
        let facts = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&FileKey::released(
                        "fixture-record".into(),
                        "7".into(),
                        "source".into(),
                    )),
                },
                SyntaxLimits::default(),
            )?
            .into_facts();
        Ok((
            FileKey::captured(
                Path::new("lib.rs"),
                rift_protocol::file_identity::FileIdentity::Blob {
                    id: rift_protocol::file_identity::GitBlobId::from_bytes([id; 20]),
                    length: u64::try_from(source.len())?,
                },
            ),
            facts,
        ))
    }

    /// Rebuild the syntax table on open while keeping unrelated tables.
    #[test]
    fn a_different_syntax_layout_rebuilds_and_stores_captured_facts() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().canonicalize()?.join("index.db");
        let previous = Connection::open(&path)?;
        previous.execute_batch("CREATE TABLE source_syntax (inputs BLOB PRIMARY KEY, analyzer TEXT NOT NULL, facts BLOB NOT NULL) WITHOUT ROWID; CREATE INDEX source_syntax_analyzer ON source_syntax(analyzer); CREATE TABLE other_store(value INTEGER); INSERT INTO other_store VALUES(7)")?;
        drop(previous);
        let store = RepositoryContent::open(path)?;
        let source = "pub fn beacon() {}\n";
        let (identity, facts) = analyzed(source, 7)?;
        remember(&store, &identity, &facts);
        store.flush()?;
        assert!(restored(&store, &identity, source));
        let reader = store.reader.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(holds_schema(&reader)?);
        assert_eq!(
            reader.query_row("SELECT value FROM other_store", [], |row| row
                .get::<_, i64>(0))?,
            7
        );
        Ok(())
    }

    #[test]
    fn a_repository_open_takes_the_workspace_open_lock_before_sqlite() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state = &directory.path().canonicalize()?;
        let name = DatabaseName::Index;
        let path = name.path(state);
        let lock_path = name.open_lock_path(state);
        let contender = open_database_lock_file(&lock_path)?;
        let store = RepositoryContent::open_checked(path, |database| {
            assert!(!database.exists());
            assert!(matches!(
                contender.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        })?;
        contender.try_lock()?;
        let reader = store.reader.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(holds_schema(&reader)?);
        Ok(())
    }

    #[test]
    fn an_open_waits_for_another_writer_of_the_file_past_the_open_wait() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().canonicalize()?.join("index.db");
        let mut other = Connection::open(&path)?;
        other.pragma_update(None, "journal_mode", "WAL")?;
        let turn = rift_core::write_turn(&path);
        let held = turn.blocking_lock();
        let writing = other.transaction_with_behavior(TransactionBehavior::Immediate)?;
        writing.execute_batch("CREATE TABLE other_store(value INTEGER)")?;

        let (started, start) = std::sync::mpsc::channel();
        let opening_path = path.clone();
        let opening = std::thread::spawn(move || {
            started.send(()).ok();
            RepositoryContent::open(opening_path).map(drop)
        });
        start.recv()?;
        std::thread::sleep(OPEN_WAIT + Duration::from_millis(200));
        writing.commit()?;
        drop(held);
        opening.join().map_err(|_| "the open panicked")??;

        let store = RepositoryContent::open(path)?;
        assert!(holds_schema(
            &store.reader.lock().unwrap_or_else(PoisonError::into_inner)
        )?);
        Ok(())
    }

    /// Creates a database at `path` with one table of payloads, and answers a connection that
    /// writes it.
    fn payloads(path: &Path) -> rusqlite::Result<Connection> {
        open_connection(path, true)?.execute_batch("CREATE TABLE payload(bytes BLOB)")?;
        open_connection(path, false)
    }

    /// The pages the log of the database at `path` holds, and how many of them its file has.
    fn log_pages(path: &Path) -> rusqlite::Result<(i64, i64)> {
        open_connection(path, false)?.query_row("PRAGMA wal_checkpoint(NOOP)", [], |row| {
            Ok((row.get(1)?, row.get(2)?))
        })
    }

    /// The log is carried over while an edit holds the file's write turn and the database's
    /// write lock. It takes neither, so an edit that arrives meanwhile waits for neither.
    #[tokio::test]
    async fn the_log_is_carried_over_while_an_edit_holds_the_writer() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().canonicalize()?.join("index.db");
        let mut writer = payloads(&path)?;
        writer.execute("INSERT INTO payload VALUES(zeroblob(8388608))", [])?;
        let turn = rift_core::write_turn(&path);
        let held = turn.lock().await;
        let edit = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        edit.execute("INSERT INTO payload VALUES(x'01')", [])?;

        // Keep both locks through the copy on a second connection. On this runtime thread
        // a blocking_lock on the write turn would panic immediately.
        let (pages, carried) = log_pages(&path)?;
        assert!(carried < pages);
        carry_log_over(&path)?;
        assert_eq!(log_pages(&path)?, (pages, pages));
        assert!(turn.try_lock().is_err());

        // A checkpoint that wants the write lock and does not get it answers busy, and copies
        // the pages all the same.
        let probe = open_connection(&path, false)?;
        probe.busy_timeout(Duration::ZERO)?;
        for (mode, expected) in [("PASSIVE", 0), ("FULL", 1)] {
            let busy: i64 =
                probe.query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |row| {
                    row.get(0)
                })?;
            assert_eq!(busy, expected, "{mode}");
        }
        edit.commit()?;
        drop(held);
        Ok(())
    }

    /// Edits with a pause after each keep the log at the size of one of them. A log with few
    /// pages stays as it is.
    #[test]
    fn the_log_starts_again_after_a_pause_between_edits() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().canonicalize()?.join("index.db");
        let writer = payloads(&path)?;
        carry_log_over(&path)?;
        assert_eq!(log_pages(&path)?.1, 0);

        let mut pages = Vec::new();
        for _ in 0..4 {
            writer.execute("INSERT INTO payload VALUES(zeroblob(6291456))", [])?;
            let held = log_pages(&path)?.0;
            pages.push(held);
            carry_log_over(&path)?;
            // The next write starts the log again, not the checkpoint.
            assert_eq!(log_pages(&path)?, (held, held));
        }
        assert!(
            pages.iter().all(|held| *held < 2 * pages[0]),
            "the log grew with every edit: {pages:?}"
        );
        Ok(())
    }

    fn remember(store: &RepositoryContent, file_key: &FileKey, facts: &Arc<SyntaxFacts>) {
        let provider = rift_syntax::registry::provider_for_extension("rs").expect("Rust provider");
        store.remember(
            file_key,
            (SyntaxLimits::default(), 0),
            provider,
            facts,
            8,
            false,
        );
    }

    fn restored(store: &RepositoryContent, file_key: &FileKey, source: &str) -> bool {
        let provider = rift_syntax::registry::provider_for_extension("rs").expect("Rust provider");
        store
            .restore(
                file_key,
                (
                    source,
                    FileKey::released("fixture-record".into(), "7".into(), "source".into()),
                ),
                (SyntaxLimits::default(), 0),
                provider,
            )
            .is_some()
    }

    #[test]
    fn stored_syntax_fits_in_a_frame_and_refuses_excess_output() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = RepositoryContent::open(directory.path().canonicalize()?.join("index.db"))?;
        let source = "pub fn beacon() {}\n";
        let (file_key, facts) = analyzed(source, 7)?;
        remember(&store, &file_key, &facts);
        store.flush()?;
        let db = Connection::open(&store.path)?;
        let frame: Vec<u8> =
            db.query_row("SELECT facts_zstd FROM source_syntax", [], |row| row.get(0))?;
        let mut plain = facts.encode()?;
        assert!(frame.len() < plain.len());
        assert_eq!(
            zstd::bulk::decompress(&frame, SYNTAX_FACTS_BYTES_MAX)?,
            plain
        );
        assert!(restored(&store, &file_key, source));
        // Trailing whitespace is valid JSON. Only the size limit rejects this record.
        plain.resize(SYNTAX_FACTS_BYTES_MAX + 1, b' ');
        db.execute(
            "UPDATE source_syntax SET facts_zstd=?1",
            [zstd::bulk::compress(&plain, 1)?],
        )?;
        assert!(!restored(&store, &file_key, source));
        Ok(())
    }

    #[test]
    fn an_undecodable_record_is_rebuilt_from_source() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = RepositoryContent::open(directory.path().canonicalize()?.join("index.db"))?;
        let source = "pub fn beacon() {}\n";
        let (file_key, facts) = analyzed(source, 7)?;
        remember(&store, &file_key, &facts);
        store.flush()?;
        let mut incomplete: serde_json::Value = serde_json::from_slice(&facts.encode()?)?;
        incomplete.as_array_mut().ok_or("record")?.pop();
        let db = Connection::open(&store.path)?;
        db.execute(
            "UPDATE source_syntax SET facts_zstd = ?1",
            [compress(&serde_json::to_vec(&incomplete)?)?],
        )?;
        assert!(!restored(&store, &file_key, source));

        let (_, rebuilt) = analyzed(source, 7)?;
        remember(&store, &file_key, &rebuilt);
        store.flush()?;
        assert!(restored(&store, &file_key, source));
        let bytes: Vec<u8> =
            db.query_row("SELECT facts_zstd FROM source_syntax", [], |row| row.get(0))?;
        assert_eq!(
            zstd::bulk::decompress(&bytes, SYNTAX_FACTS_BYTES_MAX)?,
            rebuilt.encode()?
        );
        Ok(())
    }

    /// The key of the file at `path` as a save of `length` bytes left it.
    fn saved(path: &str, length: u64) -> Result<FileKey, Box<dyn std::error::Error>> {
        let mut stat = rift_core::FileStat::of(&std::fs::metadata("Cargo.toml")?);
        stat.length = length;
        let identity = rift_core::FileIdentity::Stat(stat);
        Ok(FileKey::captured(Path::new(path), identity))
    }

    /// How many rows of syntax facts the file holds.
    fn rows(store: &RepositoryContent) -> rusqlite::Result<i64> {
        Connection::open(&store.path)?
            .query_row("SELECT count(*) FROM source_syntax", [], |row| row.get(0))
    }

    /// Saving two files many times keeps the facts of their last saves alone, beside those
    /// of the same file in another checkout, of a file whose path begins alike, and of a
    /// blob.
    #[test]
    fn saving_a_file_again_keeps_one_row_of_its_facts() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = RepositoryContent::open(directory.path().canonicalize()?.join("index.db"))?;
        let source = "pub fn beacon() {}\n";
        let (blob, facts) = analyzed(source, 7)?;
        let others = [
            blob,
            saved("/linked/lib.rs", 1)?,
            saved("/main/lib.rsx", 1)?,
        ];
        for file in &others {
            remember(&store, file, &facts);
        }
        for length in 1..=40 {
            remember(&store, &saved("/main/lib.rs", length)?, &facts);
            remember(&store, &saved("/main/main.rs", length)?, &facts);
            store.flush()?;
        }

        assert_eq!(rows(&store)?, 5);
        assert!(restored(&store, &saved("/main/lib.rs", 40)?, source));
        assert!(restored(&store, &saved("/main/main.rs", 40)?, source));
        for file in &others {
            assert!(restored(&store, file, source));
        }
        Ok(())
    }

    /// Of two saves accepted before one flush the newer is written, whichever key sorts
    /// first.
    #[test]
    fn two_saves_before_one_flush_leave_the_facts_of_the_newer() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = RepositoryContent::open(directory.path().canonicalize()?.join("index.db"))?;
        let source = "pub fn beacon() {}\n";
        let (_, facts) = analyzed(source, 7)?;
        let (earlier, newer) = (saved("/main/lib.rs", 2)?, saved("/main/lib.rs", 1)?);
        remember(&store, &earlier, &facts);
        remember(&store, &newer, &facts);
        store.flush()?;
        assert!(restored(&store, &newer, source));
        assert!(!restored(&store, &earlier, source));
        Ok(())
    }

    /// Rows of earlier saves that cannot be deleted do not fail the flush that stored the
    /// newer facts, and the next save of the file deletes them.
    #[test]
    fn a_refused_deletion_of_earlier_saves_does_not_fail_the_flush() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = RepositoryContent::open(directory.path().canonicalize()?.join("index.db"))?;
        let source = "pub fn beacon() {}\n";
        let (_, facts) = analyzed(source, 7)?;
        remember(&store, &saved("/main/lib.rs", 1)?, &facts);
        store.flush()?;
        let db = Connection::open(&store.path)?;
        db.execute_batch(
            "CREATE TRIGGER refuse_release BEFORE DELETE ON source_syntax
             BEGIN SELECT RAISE(ABORT, 'refused deletion'); END",
        )?;

        remember(&store, &saved("/main/lib.rs", 2)?, &facts);
        store.flush()?;
        assert!(restored(&store, &saved("/main/lib.rs", 2)?, source));
        assert_eq!(rows(&store)?, 2);

        db.execute_batch("DROP TRIGGER refuse_release")?;
        remember(&store, &saved("/main/lib.rs", 3)?, &facts);
        store.flush()?;
        assert!(restored(&store, &saved("/main/lib.rs", 3)?, source));
        assert_eq!(rows(&store)?, 1);
        Ok(())
    }

    /// Facts dropped before their flush are not stored, so they replace no earlier row.
    #[test]
    fn facts_dropped_before_their_flush_replace_no_earlier_save() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = RepositoryContent::open(directory.path().canonicalize()?.join("index.db"))?;
        let source = "pub fn beacon() {}\n";
        let (_, facts) = analyzed(source, 7)?;
        let (earlier, newer) = (saved("/main/lib.rs", 1)?, saved("/main/lib.rs", 2)?);
        remember(&store, &earlier, &facts);
        store.flush()?;

        let (_, dropped) = analyzed(source, 7)?;
        remember(&store, &newer, &dropped);
        let released = Arc::downgrade(&dropped);
        drop(dropped);
        assert!(released.upgrade().is_none());
        store.flush()?;
        assert!(store.pending.lock().expect("pending").is_empty());
        assert!(!restored(&store, &newer, source));
        assert!(restored(&store, &earlier, source));
        Ok(())
    }

    /// Runs one scheduled flush and waits for its blocking task: dropping the runtime
    /// waits for every blocking task it started.
    fn scheduled_flush(store: &Arc<RepositoryContent>, before_join: impl FnOnce()) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        {
            let _entered = runtime.enter();
            store.schedule_flush();
        }
        before_join();
        drop(runtime);
    }

    /// A scheduled flush that cannot write keeps the pending facts and ends, so a later
    /// schedule writes them once the store accepts writes again.
    #[test]
    fn a_failed_scheduled_flush_keeps_pending_facts_for_the_next_one() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = Arc::new(RepositoryContent::open(
            directory.path().canonicalize()?.join("index.db"),
        )?);
        let source = "pub fn beacon() {}\n";
        let (file_key, facts) = analyzed(source, 7)?;
        remember(&store, &file_key, &facts);
        Connection::open(&store.path)?.execute_batch("DROP TABLE source_syntax")?;

        scheduled_flush(&store, || {});
        assert!(!store.scheduled.load(Ordering::Acquire));
        assert_eq!(store.pending.lock().expect("pending").len(), 1);

        Connection::open(&store.path)?.execute_batch(SYNTAX_LAYOUT[0])?;
        scheduled_flush(&store, || {});
        assert!(store.pending.lock().expect("pending").is_empty());
        assert!(restored(&store, &file_key, source));
        Ok(())
    }

    /// Facts accepted while a scheduled flush writes are written by the same task: it
    /// flushes again instead of leaving them for a schedule that may never come.
    #[test]
    fn facts_accepted_during_a_scheduled_flush_are_written_by_it() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = Arc::new(RepositoryContent::open(
            directory.path().canonicalize()?.join("index.db"),
        )?);
        let (first_source, second_source) = ("pub fn beacon() {}\n", "pub fn compass() {}\n");
        let (first, first_facts) = analyzed(first_source, 7)?;
        let (second, second_facts) = analyzed(second_source, 8)?;
        remember(&store, &first, &first_facts);

        let turn = store.writer.blocking_lock();
        scheduled_flush(&store, || {
            // The flush holds a second weak reference once it took its batch, and then
            // waits for the write turn this test holds. A flush that never takes its
            // batch fails the test at the deadline.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while Arc::weak_count(&first_facts) < 2 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the scheduled flush did not take its batch within 10 s"
                );
                std::thread::yield_now();
            }
            remember(&store, &second, &second_facts);
            drop(turn);
        });

        assert!(store.pending.lock().expect("pending").is_empty());
        assert!(restored(&store, &first, first_source));
        assert!(restored(&store, &second, second_source));
        Ok(())
    }
}
