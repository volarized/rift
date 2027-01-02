//! The store's `SQLite` tables: the filler's writes and the readers' queries.
//!
//! Every statement is prepared once per connection (`prepare_cached`), and
//! each write batch commits in one `BEGIN IMMEDIATE` transaction, so the
//! write lock is held for one batch at most and parsing never runs inside it.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rift_core::{database_open_lock_path, open_database_lock_file};
use rift_error::{RiftError, errors};
use rift_protocol::read::CommitAuthor;
use rift_tracing::{Held, Histogram, ObservableUpDownCounter, Observation, ObservationGuard};
use rusqlite::{
    CachedStatement, Connection, OpenFlags, OptionalExtension as _, Transaction,
    TransactionBehavior, params,
};
use tokio::sync::{Mutex, MutexGuard};

use crate::namespace::Namespace;
use crate::record::{AnalysisFailure, CommitRecord, UnanalyzedCommit};

/// How long one connection waits for another process's write lock before `SQLite`
/// reports the database busy. Writers in this process queue on the file's
/// [`rift_core::write_turn`] first and never wait here for each other.
const BUSY_TIMEOUT: Duration = Duration::from_millis(1_000);

/// A persistent identity across linked checkouts and a generation changed in
/// the transaction publishing each batch. Independent connections can compare
/// these values, unlike `SQLite`'s connection-local data version.
pub(crate) const PUBLICATION_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS @publication(
         singleton INTEGER PRIMARY KEY CHECK(singleton=1),
         store TEXT NOT NULL,
         generation INTEGER NOT NULL
     );
     INSERT OR IGNORE INTO @publication VALUES(1, hex(randomblob(16)), 0);";

/// The history tables of one derivation. Each repository scope prefixes their SQL identifiers.
fn schema() -> String {
    format!(
        "{PUBLICATION_SCHEMA}
         CREATE TABLE IF NOT EXISTS @commits(
             row INTEGER PRIMARY KEY,
             id TEXT NOT NULL UNIQUE,
             base TEXT,
             boundary INTEGER NOT NULL,
             author_name TEXT NOT NULL,
             author_email TEXT NOT NULL,
             committed_at TEXT NOT NULL,
             time INTEGER NOT NULL,
             message TEXT NOT NULL,
             complete INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS @changed_paths(commit_row INTEGER NOT NULL, path TEXT NOT NULL);
         CREATE INDEX IF NOT EXISTS @changed_paths_commit ON @changed_paths(commit_row, path);
         CREATE TABLE IF NOT EXISTS @contribution_changes(
             commit_row INTEGER NOT NULL,
             position INTEGER NOT NULL,
             owner TEXT,
             path TEXT,
             record TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS @contribution_changes_commit
             ON @contribution_changes(commit_row, position);
         CREATE INDEX IF NOT EXISTS @contribution_changes_owner
             ON @contribution_changes(commit_row, owner, path, position);
         CREATE TABLE IF NOT EXISTS @unanalyzed_commits(
             id TEXT PRIMARY KEY NOT NULL,
             base TEXT,
             boundary INTEGER NOT NULL,
             reason TEXT NOT NULL,
             lasting INTEGER NOT NULL
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS @commit_text USING fts5(
             message, content='@commits', content_rowid='row', tokenize='{tokenizer}'
         );",
        tokenizer = rift_ranking::CORPUS_TOKENIZER,
    )
}

/// The tables whose rows belong to one commit row.
const COMMIT_CHILD_TABLES: [&str; 2] = ["contribution_changes", "changed_paths"];

/// Opens one connection to `database` in WAL mode, where a writer never
/// blocks a reader. The open is one `db.client.operation.duration` point.
fn connect(database: &Path) -> Result<Connection, RiftError> {
    timed(CONNECT_OPERATION, || open_connection(database, false))
}

/// Only schema preparation can create the database and switch its journal mode.
fn open_connection(database: &Path, prepare: bool) -> Result<Connection, RiftError> {
    let mut flags = OpenFlags::default();
    flags.set(OpenFlags::SQLITE_OPEN_CREATE, prepare);
    let connection = Connection::open_with_flags(database, flags).map_err(|source| {
        errors::history_store::database()
            .operation("open store")
            .detail(source)
            .error()
    })?;
    // A repository store shares the index file, whose write-ahead log stays for the next
    // open; closing this connection must not checkpoint and sync it.
    connection
        .set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .map_err(|source| {
            errors::history_store::database()
                .operation("keep the write-ahead log on close")
                .detail(source)
                .error()
        })?;
    #[cfg(test)]
    let wait = tests::open_wait(prepare);
    #[cfg(not(test))]
    let wait = BUSY_TIMEOUT;
    connection.busy_timeout(wait).map_err(|source| {
        errors::history_store::database()
            .operation("set busy timeout")
            .detail(source)
            .error()
    })?;
    #[cfg(test)]
    let mut connection = connection;
    if prepare {
        #[cfg(test)]
        tests::gate_wal_commit(&mut connection);
        enter_wal(&connection).map_err(|source| {
            errors::history_store::database()
                .operation("enter WAL mode")
                .detail(source)
                .error()
        })?;
    }
    connection
        .pragma_update(None, "synchronous", "NORMAL")
        .map_err(|source| {
            errors::history_store::database()
                .operation("set synchronous mode")
                .detail(source)
                .error()
        })?;
    Ok(connection)
}

fn enter_wal(connection: &Connection) -> rusqlite::Result<()> {
    let mode: String = connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    if mode == "wal" {
        Ok(())
    } else {
        Err(rusqlite::Error::InvalidQuery)
    }
}

/// Creates the store's tables when the file lacks them.
pub(crate) fn create_schema(
    database: &Path,
    revision: Option<&str>,
) -> Result<Namespace, RiftError> {
    // Take the companion lock before opening SQLite, so another preparer cannot
    // hold a rollback-journal read lock while this one changes the file header.
    let lock_path = database_open_lock_path(database);
    let lock_error = |source| {
        errors::history_store::folder()
            .operation("lock store open")
            .path(&lock_path)
            .detail(source)
            .error()
    };
    let lock = open_database_lock_file(&lock_path).map_err(lock_error)?;
    #[cfg(test)]
    tests::report_open_wait(&lock);
    lock.lock().map_err(lock_error)?;
    let mut db = timed(CONNECT_OPERATION, || open_connection(database, true))?;
    let existing = match revision {
        Some(revision) => Namespace::find(&db, revision),
        None => Ok(Some(Namespace::default())),
    }
    .map_err(|source| {
        errors::history_store::database()
            .operation("read history scopes")
            .detail(source)
            .error()
    })?;
    if let Some(scope) = existing
        && current_schema(&db, scope).map_err(|source| {
            errors::history_store::database()
                .operation("read history tables")
                .detail(source)
                .error()
        })?
    {
        return Ok(scope);
    }
    let turn = rift_core::write_turn(database);
    let _turn = wait_for_turn(&turn);
    if let Some(scope) = existing {
        if current_schema(&db, scope).map_err(|source| {
            errors::history_store::database()
                .operation("read history tables")
                .detail(source)
                .error()
        })? {
            return Ok(scope);
        }
        scope.rebuild(&mut db, &schema()).map_err(|source| {
            errors::history_store::database()
                .operation("rebuild history tables")
                .detail(source)
                .error()
        })?;
        return Ok(scope);
    }
    Namespace::create(&mut db, revision, &schema()).map_err(|source| {
        errors::history_store::database()
            .operation("create store tables")
            .detail(source)
            .error()
    })
}

fn current_schema(db: &Connection, scope: Namespace) -> rusqlite::Result<bool> {
    Ok(current_tables(db, scope)?
        && db
            .prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1")?
            .exists([scope.sql("@publication")])?)
}

pub(crate) fn current_tables(db: &Connection, scope: Namespace) -> rusqlite::Result<bool> {
    for (table, expected) in [
        (
            "commits",
            &[
                "row",
                "id",
                "base",
                "boundary",
                "author_name",
                "author_email",
                "committed_at",
                "time",
                "message",
                "complete",
            ][..],
        ),
        ("changed_paths", &["commit_row", "path"][..]),
        (
            "contribution_changes",
            &["commit_row", "position", "owner", "path", "record"][..],
        ),
        (
            "unanalyzed_commits",
            &["id", "base", "boundary", "reason", "lasting"][..],
        ),
    ] {
        let actual = db
            .prepare_cached("SELECT name FROM pragma_table_info(?1) ORDER BY cid")?
            .query_map([scope.sql(&format!("@{table}"))], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if actual != expected {
            return Ok(false);
        }
    }
    Ok(scope
        .prepare(db, "SELECT message FROM @commit_text LIMIT 0")
        .is_ok())
}

pub(crate) fn drop_scope(
    database: &Path,
    revision: &str,
    expected: Namespace,
) -> Result<(), RiftError> {
    let mut db = connect(database)?;
    let turn = rift_core::write_turn(database);
    let _turn = wait_for_turn(&turn);
    Namespace::drop_released(&mut db, revision, expected).map_err(|source| {
        errors::history_store::database()
            .operation("sweep history scope")
            .detail(source)
            .error()
    })
}

pub(crate) fn has_scope(database: &Path, revision: &str) -> Result<bool, RiftError> {
    Ok(find_scope(database, revision)?.is_some())
}

pub(crate) fn find_scope(database: &Path, revision: &str) -> Result<Option<Namespace>, RiftError> {
    let db = scope_reader(database)?;
    Namespace::find(&db, revision).map_err(|source| {
        errors::history_store::database()
            .operation("read history scopes")
            .detail(source)
            .error()
    })
}

pub(crate) fn scopes(database: &Path) -> Result<Vec<(Namespace, String)>, RiftError> {
    let db = scope_reader(database)?;
    Namespace::all(&db).map_err(|source| {
        errors::history_store::database()
            .operation("read history scopes")
            .detail(source)
            .error()
    })
}

fn scope_reader(database: &Path) -> Result<Connection, RiftError> {
    Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(
        |source| {
            errors::history_store::database()
                .operation("read history scopes")
                .detail(source)
                .error()
        },
    )
}

/// What the store holds for one commit: what it was compared with, whether
/// history past it is out of reach, and why its analysis failed, if it did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldCommit {
    /// The commit it was compared with.
    pub base: Option<String>,
    /// Whether history past it is out of the store's reach.
    pub boundary: bool,
    /// Why the store holds no comparison; absent for an analyzed commit.
    pub failure: Option<AnalysisFailure>,
}

/// The one writer of a store: the fill lock, a write connection, and the database
/// file's in-process write turn.
#[derive(Debug)]
pub struct StoreFiller {
    scope: Namespace,
    _live: Arc<Held<File>>,
    connection: Connection,
    turn: Arc<Mutex<()>>,
    _fill: Held<File>,
    /// Keeps the store's file sizes reported while the filler lives; absent where the
    /// process installed no meter.
    _sizes: Option<ObservationGuard>,
}

impl StoreFiller {
    /// Opens the write connection while `fill` holds the fill lock, and reports the sizes
    /// of the store's database file and write-ahead log in `sqlite.file.size` until the
    /// filler drops.
    pub(crate) fn open(
        database: &Path,
        fill: Held<File>,
        scope: Namespace,
        live: Arc<Held<File>>,
    ) -> Result<Self, RiftError> {
        let connection = connect(database)?;
        let sizes = database.to_path_buf();
        Ok(Self {
            connection,
            turn: rift_core::write_turn(database),
            _fill: fill,
            _live: live,
            scope,
            _sizes: FILE_SIZE.observe(move |observation| observe_file_sizes(&sizes, observation)),
        })
    }

    /// The write connection, so a test reaches the tables directly.
    #[cfg(test)]
    pub(crate) const fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Every commit the store holds, keyed by commit id.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses the read.
    pub fn held(&self) -> Result<HashMap<String, HeldCommit>, RiftError> {
        held_commits(&self.connection, self.scope)
    }

    /// Writes one batch in one `BEGIN IMMEDIATE` transaction. A commit the
    /// store already holds under another base, or as unanalyzed, is replaced whole.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses a statement; the batch then
    /// writes nothing.
    pub fn write_batch(&mut self, batch: &[CommitRecord]) -> Result<(), RiftError> {
        in_write_transaction(
            &mut self.connection,
            &self.turn,
            self.scope,
            INSERT_OPERATION,
            ["begin batch", "commit batch"],
            |transaction| {
                for commit in batch {
                    delete_held(transaction, &commit.id)?;
                    write_commit(transaction, commit)?;
                }
                Ok(())
            },
        )
    }

    /// Records commits whose analysis failed, in one `BEGIN IMMEDIATE` transaction, each in
    /// place of what the store held for it. A commit the store holds analyzed under the same
    /// base stays as it is: a later failure takes nothing from that comparison.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses a statement; the call then
    /// writes nothing.
    pub fn write_unanalyzed(&mut self, commits: &[UnanalyzedCommit]) -> Result<(), RiftError> {
        in_write_transaction(
            &mut self.connection,
            &self.turn,
            self.scope,
            INSERT_OPERATION,
            ["begin batch", "commit batch"],
            |transaction| {
                for commit in commits {
                    if holds_analyzed(transaction, commit)? {
                        continue;
                    }
                    delete_held(transaction, &commit.id)?;
                    if let Some(facts) = &commit.facts {
                        write_commit(transaction, facts)?;
                    }
                    transaction
                        .prepare("INSERT INTO @unanalyzed_commits VALUES (?1, ?2, ?3, ?4, ?5)")
                        .and_then(|mut statement| {
                            statement.execute(params![
                                commit.id,
                                commit.base,
                                commit.boundary,
                                commit.failure.reason,
                                commit.failure.lasting
                            ])
                        })
                        .map_err(|source| {
                            errors::history_store::database()
                                .operation("write unanalyzed commit")
                                .detail(source)
                                .error()
                        })?;
                }
                Ok(())
            },
        )
    }

    /// Moves the write-ahead log's pages into the database file and truncates the log,
    /// so the file sizes read afterwards count what the store holds. A reader that still
    /// holds the log keeps it, which `SQLite` reports as busy, not as a failure.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses the checkpoint.
    pub fn checkpoint(&mut self) -> Result<(), RiftError> {
        let _turn = wait_for_turn(&self.turn);
        self.connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .map_err(|source| {
                errors::history_store::database()
                    .operation("checkpoint the write-ahead log")
                    .detail(source)
                    .error()
            })
    }

    /// Deletes every commit outside `keep`, index entries first, and each failure recorded
    /// for one. Returns how many commits went.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses a statement; the trim then
    /// deletes nothing.
    pub fn trim(&mut self, keep: &BTreeSet<String>) -> Result<usize, RiftError> {
        in_write_transaction(
            &mut self.connection,
            &self.turn,
            self.scope,
            TRIM_OPERATION,
            ["begin trim", "commit trim"],
            |transaction| {
                let held: Vec<(i64, String)> = transaction
                    .prepare("SELECT row, id FROM @commits")
                    .and_then(|mut statement| {
                        statement
                            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                            .collect()
                    })
                    .map_err(|source| {
                        errors::history_store::database()
                            .operation("read held commits")
                            .detail(source)
                            .error()
                    })?;
                let mut deleted = 0_usize;
                for (row, _) in held.iter().filter(|(_, id)| !keep.contains(id)) {
                    delete_commit(transaction, *row)?;
                    deleted += 1;
                }
                trim_unanalyzed(transaction, keep)?;
                Ok(deleted)
            },
        )
    }

    /// Checks the message index against the commit rows it names: `SQLite`'s
    /// full-text `integrity-check` with `rank` 1 compares the two.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the index and the commit rows disagree.
    pub fn check_message_index(&self) -> Result<(), RiftError> {
        self.connection
            .execute(
                &self.scope.sql(
                    "INSERT INTO @commit_text(@commit_text, rank) VALUES('integrity-check', 1)",
                ),
                [],
            )
            .map(|_| ())
            .map_err(|source| {
                errors::history_store::database()
                    .operation("check message index")
                    .detail(source)
                    .error()
            })
    }
}

/// The instrumentation scope of every instrument this crate declares: its Cargo package
/// name and version.
const SCOPE: rift_tracing::InstrumentScope =
    rift_tracing::InstrumentScope::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));

/// The store's name as every signal of its database carries it, `db.namespace`.
const DB_NAMESPACE: &str = "history";
/// `sqlite.write_lock.wait.duration`: how long `BEGIN IMMEDIATE` waited for the write
/// lock, with the result code as `error.type` when it failed.
static WRITE_LOCK_WAIT: Histogram<2> = Histogram::declare(
    SCOPE,
    "sqlite.write_lock.wait.duration",
    &["db.namespace", "error.type"],
);
/// `sqlite.transaction.duration`: one write transaction from its begin to its commit or
/// rollback, by `sqlite.transaction.result`.
static TRANSACTION_DURATION: Histogram<2> = Histogram::declare(
    SCOPE,
    "sqlite.transaction.duration",
    &["db.namespace", "sqlite.transaction.result"],
);
/// `sqlite.commit.duration`: one `COMMIT`, a checkpoint it runs included.
static COMMIT_DURATION: Histogram<1> =
    Histogram::declare(SCOPE, "sqlite.commit.duration", &["db.namespace"]);
/// `sqlite.transaction.statement.count`: the statements one write transaction ran, its
/// begin and its end left out.
static TRANSACTION_STATEMENTS: Histogram<1, u64> = Histogram::declare_count(
    SCOPE,
    "sqlite.transaction.statement.count",
    "{statement}",
    &["db.namespace"],
    &rift_tracing::STATEMENT_BOUNDARIES,
);
/// `db.client.operation.duration`: one operation on a store connection, by
/// `db.operation.name`; a failed one adds `error.type` `_OTHER`, and the busy or locked
/// result code as `db.response.status_code`.
static OPERATION_DURATION: Histogram<5> = Histogram::declare(
    SCOPE,
    "db.client.operation.duration",
    &[
        "db.system.name",
        "db.namespace",
        "db.operation.name",
        "db.response.status_code",
        "error.type",
    ],
);
/// The `db.system.name` of the store.
const DB_SYSTEM: &str = "sqlite";
/// The `db.operation.name` of one connection's open.
const CONNECT_OPERATION: &str = "connect";
/// The `db.operation.name` of one batch's writes, inside its transaction.
const INSERT_OPERATION: &str = "insert";
/// The `db.operation.name` of one trim's deletes, inside its transaction.
const TRIM_OPERATION: &str = "trim";
/// The `db.operation.name` of one read connection's query.
const QUERY_OPERATION: &str = "query";
/// `sqlite.file.size`: the size of the store's database file and of its write-ahead log,
/// read when the meter collects.
static FILE_SIZE: ObservableUpDownCounter<2> = ObservableUpDownCounter::declare(
    SCOPE,
    "sqlite.file.size",
    "By",
    &["db.namespace", "sqlite.file.type"],
);

/// Runs one operation named `operation` and records its duration in
/// `db.client.operation.duration`, labeled by the `SQLite` failure the refusal's source
/// chain carries. A regressed clock records nothing and keeps the operation's result.
fn timed<Answer>(
    operation: &'static str,
    run: impl FnOnce() -> Result<Answer, RiftError>,
) -> Result<Answer, RiftError> {
    let result;
    let took = rift_tracing::measure_elapsed!("db.client.operation", {
        result = run();
    })
    .ok()
    .map(|((), measurement)| measurement.elapsed());
    if let Some(took) = took {
        let (status, failed) = match &result {
            Ok(_) => ("", ""),
            Err(refusal) => {
                match sqlite_cause(refusal).map_or("_OTHER", rift_tracing::sqlite_error_type) {
                    "_OTHER" => ("", "_OTHER"),
                    code => (code, "_OTHER"),
                }
            }
        };
        OPERATION_DURATION
            .labeled([DB_SYSTEM, DB_NAMESPACE, operation, status, failed])
            .record(took);
    }
    result
}

/// The `SQLite` failure in `refusal`'s source chain, when it carries one.
fn sqlite_cause(refusal: &RiftError) -> Option<&rusqlite::Error> {
    std::iter::successors(std::error::Error::source(refusal), |cause| cause.source())
        .find_map(|cause| cause.downcast_ref::<rusqlite::Error>())
}

/// Reports the sizes of the database file at `path` and of its write-ahead log: two
/// `fs::metadata` calls. A file that does not exist reports nothing.
fn observe_file_sizes(path: &Path, observation: &Observation<'_, 2>) {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    for (kind, file) in [("database", path), ("wal", Path::new(&wal))] {
        if let Ok(metadata) = std::fs::metadata(file) {
            observation.observe([DB_NAMESPACE, kind], metadata.len());
        }
    }
}

/// One write transaction and the statements it started, counted as each is prepared:
/// every write prepares the one statement it runs.
struct CountedTransaction<'connection> {
    scope: Namespace,
    transaction: Transaction<'connection>,
    statements: Cell<u64>,
}

impl CountedTransaction<'_> {
    /// Prepares `sql` through the connection's statement cache and counts it.
    fn prepare(&self, sql: &str) -> rusqlite::Result<CachedStatement<'_>> {
        self.statements.set(self.statements.get().saturating_add(1));
        self.scope.prepare(&self.transaction, sql)
    }
}

/// Runs `body` inside one `BEGIN IMMEDIATE` transaction on `connection` and commits
/// what it wrote; a failed `body` rolls back. `operations` name the begin and the commit
/// in a refusal. The transaction runs inside `turn`, the database file's in-process write
/// turn, so `BEGIN IMMEDIATE` waits in the busy handler only for another process.
///
/// It records the wait for the write turn as `history.write_turn_wait`, the wait for the
/// write lock, `body` as the
/// `db.client.operation.duration` point of `operation`, the statements `body` started, the
/// commit, and the transaction from its begin to its commit or rollback, all under
/// `db.namespace` = `history`.
fn in_write_transaction<Answer>(
    connection: &mut Connection,
    turn: &Mutex<()>,
    scope: Namespace,
    operation: &'static str,
    operations: [&'static str; 2],
    body: impl FnOnce(&CountedTransaction<'_>) -> Result<Answer, RiftError>,
) -> Result<Answer, RiftError> {
    let [begin_operation, commit_operation] = operations;
    let held = wait_for_turn(turn);
    let begun;
    let waited = rift_tracing::measure_elapsed!("sqlite.write_lock.wait", {
        begun = connection.transaction_with_behavior(TransactionBehavior::Immediate);
    })
    .ok()
    .map(|((), waited)| waited);
    if let Some(waited) = waited {
        let failed = begun
            .as_ref()
            .err()
            .map_or("", rift_tracing::sqlite_error_type);
        WRITE_LOCK_WAIT
            .labeled([DB_NAMESPACE, failed])
            .record(waited.elapsed());
    }
    let transaction = begun.map_err(|source| match source.sqlite_error_code() {
        // Every writer of the file in this process waits for the write turn, so only
        // another process holds the write lock past the busy timeout.
        Some(rusqlite::ErrorCode::DatabaseBusy) => errors::history_store::busy()
            .operation(begin_operation)
            .wait_ms(u64::try_from(BUSY_TIMEOUT.as_millis()).unwrap_or(u64::MAX))
            .error(),
        _ => errors::history_store::database()
            .operation(begin_operation)
            .detail(source)
            .error(),
    })?;
    let ended;
    let lasted = rift_tracing::measure_elapsed!("sqlite.transaction", {
        ended = finish_transaction(transaction, scope, operation, body, commit_operation);
    })
    .ok()
    .map(|((), lasted)| lasted);
    drop(held);
    let (answer, result) = ended;
    if let Some(lasted) = lasted {
        TRANSACTION_DURATION
            .labeled([DB_NAMESPACE, result])
            .record(lasted.elapsed());
    }
    answer
}

/// Runs `body` in `transaction` as `operation`, then commits it, or rolls it back when
/// `body` fails; answers `body`'s answer, or the failure, with the
/// `sqlite.transaction.result` it ended with. `commit` names the commit in a refusal.
fn finish_transaction<Answer>(
    transaction: Transaction<'_>,
    scope: Namespace,
    operation: &'static str,
    body: impl FnOnce(&CountedTransaction<'_>) -> Result<Answer, RiftError>,
    commit: &'static str,
) -> (Result<Answer, RiftError>, &'static str) {
    let counted = CountedTransaction {
        transaction,
        scope,
        statements: Cell::new(0),
    };
    let answered = timed(operation, || {
        let before = counted.transaction.total_changes();
        let answer = body(&counted)?;
        if counted.transaction.total_changes() != before {
            counted
                .prepare("UPDATE @publication SET generation=generation+1 WHERE singleton=1")
                .and_then(|mut statement| statement.execute([]))
                .map_err(|source| {
                    errors::history_store::database()
                        .operation("publish history generation")
                        .detail(source)
                        .error()
                })?;
        }
        Ok(answer)
    });
    TRANSACTION_STATEMENTS
        .labeled([DB_NAMESPACE])
        .record(counted.statements.get());
    let CountedTransaction { transaction, .. } = counted;
    let answer = match answered {
        Ok(answer) => answer,
        Err(failure) => {
            drop(transaction);
            return (Err(failure), "rollback");
        }
    };
    let committed;
    let measured = rift_tracing::measure_elapsed!("sqlite.commit", {
        committed = transaction.commit();
    });
    if let Ok(((), measured)) = measured {
        COMMIT_DURATION
            .labeled([DB_NAMESPACE])
            .record(measured.elapsed());
    }
    match committed {
        Ok(()) => (Ok(answer), "commit"),
        Err(source) => (
            errors::history_store::database()
                .operation(commit)
                .detail(source)
                .fail(),
            "rollback",
        ),
    }
}

/// Waits for the database file's write turn, recorded as `history.write_turn_wait`. The
/// store's writers run off the async runtime, on `spawn_blocking` and pool threads, where
/// `tokio` admits `blocking_lock`.
fn wait_for_turn(turn: &Mutex<()>) -> MutexGuard<'_, ()> {
    rift_tracing::traced!(
        component = "history",
        operation = "history.write_turn_wait",
        { turn.blocking_lock() }
    )
}

/// Every commit the store `connection` reads holds, keyed by commit id. The read is one
/// `db.client.operation.duration` point.
fn held_commits(
    connection: &Connection,
    scope: Namespace,
) -> Result<HashMap<String, HeldCommit>, RiftError> {
    timed(QUERY_OPERATION, || {
        scope
            .prepare(
                connection,
                "SELECT id, base, boundary, reason, lasting FROM @unanalyzed_commits UNION ALL \
                 SELECT id, base, boundary, NULL, NULL FROM @commits \
                 WHERE id NOT IN (SELECT id FROM @unanalyzed_commits)",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| Ok((row.get::<_, String>(0)?, held_commit(row)?)))?
                    .collect::<Result<_, _>>()
            })
            .map_err(|source| {
                errors::history_store::database()
                    .operation("read held commits")
                    .detail(source)
                    .error()
            })
    })
}

/// The held commit of one row: its id, base, boundary, and failure reason and whether the
/// failure lasts, both `NULL` for an analyzed commit.
fn held_commit(row: &rusqlite::Row<'_>) -> rusqlite::Result<HeldCommit> {
    let reason: Option<String> = row.get(3)?;
    Ok(HeldCommit {
        base: row.get(1)?,
        boundary: row.get(2)?,
        failure: reason
            .map(|reason| {
                Ok::<_, rusqlite::Error>(AnalysisFailure {
                    reason,
                    lasting: row.get(4)?,
                })
            })
            .transpose()?,
    })
}

/// Whether the store holds `commit` analyzed, compared with the same base.
fn holds_analyzed(
    transaction: &CountedTransaction<'_>,
    commit: &UnanalyzedCommit,
) -> Result<bool, RiftError> {
    transaction
        .prepare(
            "SELECT 1 FROM @commits WHERE id = ?1 AND base IS ?2 AND boundary = ?3 \
             AND id NOT IN (SELECT id FROM @unanalyzed_commits)",
        )
        .and_then(|mut statement| {
            statement.exists(params![commit.id, commit.base, commit.boundary])
        })
        .map_err(|source| {
            errors::history_store::database()
                .operation("read held commit")
                .detail(source)
                .error()
        })
}

/// Deletes what the store holds for the commit `id`: its rows and its recorded failure.
fn delete_held(transaction: &CountedTransaction<'_>, id: &str) -> Result<(), RiftError> {
    let held: Option<i64> = transaction
        .prepare("SELECT row FROM @commits WHERE id = ?1")
        .and_then(|mut statement| statement.query_row([id], |row| row.get(0)).optional())
        .map_err(|source| {
            errors::history_store::database()
                .operation("read held commit")
                .detail(source)
                .error()
        })?;
    if let Some(row) = held {
        delete_commit(transaction, row)?;
    }
    delete_failure(transaction, id)
}

/// Deletes the failure recorded for the commit `id`, if there is one.
fn delete_failure(transaction: &CountedTransaction<'_>, id: &str) -> Result<(), RiftError> {
    transaction
        .prepare("DELETE FROM @unanalyzed_commits WHERE id = ?1")
        .and_then(|mut statement| statement.execute([id]))
        .map(|_| ())
        .map_err(|source| {
            errors::history_store::database()
                .operation("delete unanalyzed commit")
                .detail(source)
                .error()
        })
}

/// Deletes each failure recorded for a commit outside `keep`.
fn trim_unanalyzed(
    transaction: &CountedTransaction<'_>,
    keep: &BTreeSet<String>,
) -> Result<(), RiftError> {
    let failed: Vec<String> = transaction
        .prepare("SELECT id FROM @unanalyzed_commits")
        .and_then(|mut statement| statement.query_map([], |row| row.get(0))?.collect())
        .map_err(|source| {
            errors::history_store::database()
                .operation("read unanalyzed commits")
                .detail(source)
                .error()
        })?;
    for id in failed.iter().filter(|id| !keep.contains(*id)) {
        delete_failure(transaction, id)?;
    }
    Ok(())
}

/// Writes one commit's rows, the message index entry after the commit row.
fn write_commit(
    transaction: &CountedTransaction<'_>,
    commit: &CommitRecord,
) -> Result<(), RiftError> {
    transaction
        .prepare(
            "INSERT INTO @commits(id, base, boundary, author_name, author_email, committed_at, \
             time, message, complete) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .and_then(|mut statement| {
            statement.execute(params![
                commit.id,
                commit.base,
                commit.boundary,
                commit.author.name,
                commit.author.email,
                commit.committed_at,
                commit.time,
                commit.message,
                commit.complete
            ])
        })
        .map_err(|source| {
            errors::history_store::database()
                .operation("write commit")
                .detail(source)
                .error()
        })?;
    let row = transaction.transaction.last_insert_rowid();
    transaction
        .prepare("INSERT INTO @commit_text(rowid, message) VALUES (?1, ?2)")
        .and_then(|mut statement| statement.execute(params![row, commit.message]))
        .map_err(|source| {
            errors::history_store::database()
                .operation("index commit message")
                .detail(source)
                .error()
        })?;
    for path in &commit.paths {
        transaction
            .prepare("INSERT INTO @changed_paths VALUES (?1, ?2)")
            .and_then(|mut statement| statement.execute(params![row, path]))
            .map_err(|source| {
                errors::history_store::database()
                    .operation("write changed path")
                    .detail(source)
                    .error()
            })?;
    }
    for (position, change) in commit.contributions.iter().enumerate() {
        let record = serde_json::to_string(change).map_err(|source| {
            errors::history_store::database()
                .operation("encode contribution change")
                .detail(source)
                .error()
        })?;
        transaction
            .prepare("INSERT INTO @contribution_changes VALUES (?1, ?2, ?3, ?4, ?5)")
            .and_then(|mut statement| {
                statement.execute(params![
                    row,
                    i64::try_from(position).unwrap_or(i64::MAX),
                    change
                        .after
                        .as_ref()
                        .or(change.before.as_ref())
                        .map(ToString::to_string),
                    change
                        .change
                        .after
                        .as_ref()
                        .or(change.change.before.as_ref())
                        .and_then(|identity| match identity.source.target() {
                            rift_protocol::identity::SourceTarget::Path(path) =>
                                Some(path.as_str()),
                            _ => None,
                        }),
                    record
                ])
            })
            .map_err(|source| {
                errors::history_store::database()
                    .operation("write contribution change")
                    .detail(source)
                    .error()
            })?;
    }
    Ok(())
}

/// Deletes one commit row and every row that belongs to it. The message
/// index entry goes first, while the commit row still holds the message it
/// was indexed from.
fn delete_commit(transaction: &CountedTransaction<'_>, row: i64) -> Result<(), RiftError> {
    transaction
        .prepare(
            "INSERT INTO @commit_text(@commit_text, rowid, message) \
             SELECT 'delete', row, message FROM @commits WHERE row = ?1",
        )
        .and_then(|mut statement| statement.execute([row]))
        .map_err(|source| {
            errors::history_store::database()
                .operation("delete message index entry")
                .detail(source)
                .error()
        })?;
    for table in COMMIT_CHILD_TABLES {
        transaction
            .prepare(&format!("DELETE FROM @{table} WHERE commit_row = ?1"))
            .and_then(|mut statement| statement.execute([row]))
            .map_err(|source| {
                errors::history_store::database()
                    .operation("delete commit rows")
                    .detail(source)
                    .error()
            })?;
    }
    transaction
        .prepare("DELETE FROM @commits WHERE row = ?1")
        .and_then(|mut statement| statement.execute([row]))
        .map_err(|source| {
            errors::history_store::database()
                .operation("delete commit")
                .detail(source)
                .error()
        })?;
    Ok(())
}

/// Opens read connections to one store file.
#[derive(Clone, Debug)]
pub struct StoreReader {
    scope: Namespace,
    live: Arc<Held<File>>,
    database: Arc<Path>,
}

impl StoreReader {
    pub(crate) fn new(database: PathBuf, scope: Namespace, live: Arc<Held<File>>) -> Self {
        Self {
            database: Arc::from(database),
            scope,
            live,
        }
    }

    fn same_store(&self, other: &Self) -> bool {
        self.database == other.database && self.scope == other.scope
    }

    /// Opens an autocommit read connection for single queries and polls.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses the file.
    pub fn connect(&self) -> Result<StoreReads, RiftError> {
        let connection = connect(&self.database)?;
        connection
            .pragma_update(None, "query_only", true)
            .map_err(|source| {
                errors::history_store::database()
                    .operation("enter read-only mode")
                    .detail(source)
                    .error()
            })?;
        Ok(StoreReads {
            connection,
            scope: self.scope,
            _live: Arc::clone(&self.live),
        })
    }

    /// Opens a read connection whose first query fixes the view for one answer.
    /// Dropping the connection ends the transaction and releases the WAL snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses the connection or transaction.
    pub fn snapshot(&self) -> Result<StoreReads, RiftError> {
        let reads = self.connect()?;
        reads
            .connection
            .execute_batch("BEGIN DEFERRED")
            .map_err(|source| {
                errors::history_store::database()
                    .operation("begin history read")
                    .detail(source)
                    .error()
            })?;
        Ok(reads)
    }
}

/// Lazily keeps one snapshot per history store while an answer collects its reads.
#[derive(Debug, Default)]
pub struct StoreSnapshots {
    reads: std::sync::Mutex<Vec<(StoreReader, StoreReads)>>,
}

impl StoreSnapshots {
    /// Whether this answer already read the store.
    #[must_use]
    pub fn contains(&self, reader: &StoreReader) -> bool {
        self.reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|(held, _)| held.same_store(reader))
    }

    /// Identifies the exact snapshot read by a single-store producer, even
    /// if a writer has since committed another fill or trim.
    ///
    /// # Errors
    ///
    /// Refuses a missing or ambiguous snapshot or an unreadable generation.
    pub fn publication(&self) -> Result<(String, u64), RiftError> {
        let reads = self
            .reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let [(_, snapshot)] = reads.as_slice() else {
            return errors::history_store::database()
                .operation("read history generation")
                .detail("expected exactly one history snapshot")
                .fail();
        };
        snapshot
            .scope
            .prepare(
                &snapshot.connection,
                "SELECT store, generation FROM @publication WHERE singleton=1",
            )
            .and_then(|mut statement| {
                statement.query_row([], |row| {
                    let generation: i64 = row.get(1)?;
                    let generation = u64::try_from(generation)
                        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, generation))?;
                    Ok((row.get(0)?, generation))
                })
            })
            .map_err(|source| {
                errors::history_store::database()
                    .operation("read history generation")
                    .detail(source)
                    .error()
            })
    }

    /// Reads from the answer's snapshot. The second argument is true if the
    /// snapshot is new, before any reads have been accepted from it.
    ///
    /// # Errors
    ///
    /// Returns the snapshot open error or the error from `answer`.
    pub fn read<T>(
        &self,
        reader: &StoreReader,
        answer: impl FnOnce(&mut StoreReads, bool) -> Result<T, RiftError>,
    ) -> Result<T, RiftError> {
        let mut reads = self
            .reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, snapshot)) = reads.iter_mut().find(|(held, _)| held.same_store(reader)) {
            return answer(snapshot, false);
        }
        let mut snapshot = reader.snapshot()?;
        let result = answer(&mut snapshot, true)?;
        reads.push((reader.clone(), snapshot));
        Ok(result)
    }
}

/// One commit as the store holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCommit {
    row: i64,
    /// The commit id, full lowercase hex.
    pub id: String,
    /// The commit it was compared with.
    pub base: Option<String>,
    /// Whether history past it is out of the store's reach.
    pub boundary: bool,
    /// Whether the captured comparison covers every selected path.
    pub complete: bool,
    /// The author the commit records.
    pub author: CommitAuthor,
    /// The committer time, an RFC 3339 date-time carrying the recorded
    /// offset.
    pub committed_at: String,
    /// The full commit message.
    pub message: String,
}

impl StoredCommit {
    /// The message's first line; `None` for an empty one.
    #[must_use]
    pub fn summary(&self) -> Option<&str> {
        self.message
            .lines()
            .next()
            .map(str::trim_end)
            .filter(|line| !line.is_empty())
    }
}

/// One read connection's queries.
#[derive(Debug)]
pub struct StoreReads {
    // Close SQLite before releasing the file's live lock.
    connection: Connection,
    scope: Namespace,
    _live: Arc<Held<File>>,
}

impl StoreReads {
    /// The read connection, so a test reaches the tables directly.
    #[cfg(test)]
    pub(crate) const fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Every commit the store holds, keyed by commit id, as the filler reads
    /// them: a server whose task does not hold the fill lock plans against
    /// this to know how far another server's fill has got.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses the read.
    pub fn held(&self) -> Result<HashMap<String, HeldCommit>, RiftError> {
        held_commits(&self.connection, self.scope)
    }

    /// The commit `id` names, when the store holds it.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses the read.
    pub fn commit(&self, id: &str) -> Result<Option<StoredCommit>, RiftError> {
        timed(QUERY_OPERATION, || {
            self.scope
                .prepare(
                    &self.connection,
                    "SELECT row, id, base, boundary, author_name, author_email, committed_at, \
                     message, complete FROM @commits WHERE id = ?1",
                )
                .and_then(|mut statement| {
                    statement
                        .query_row([id], |row| {
                            Ok(StoredCommit {
                                row: row.get(0)?,
                                id: row.get(1)?,
                                base: row.get(2)?,
                                boundary: row.get(3)?,
                                author: CommitAuthor {
                                    name: row.get(4)?,
                                    email: row.get(5)?,
                                },
                                committed_at: row.get(6)?,
                                message: row.get(7)?,
                                complete: row.get(8)?,
                            })
                        })
                        .optional()
                })
                .map_err(|source| {
                    errors::history_store::database()
                        .operation("read commit")
                        .detail(source)
                        .error()
                })
        })
    }

    /// What the store holds for the commit `id` names when its analysis failed.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses the read.
    pub fn unanalyzed(&self, id: &str) -> Result<Option<HeldCommit>, RiftError> {
        timed(QUERY_OPERATION, || {
            self.scope
                .prepare(
                    &self.connection,
                    "SELECT id, base, boundary, reason, lasting FROM @unanalyzed_commits \
                     WHERE id = ?1",
                )
                .and_then(|mut statement| statement.query_row([id], held_commit).optional())
                .map_err(|source| {
                    errors::history_store::database()
                        .operation("read unanalyzed commit")
                        .detail(source)
                        .error()
                })
        })
    }

    /// Reads only the captured changes for one owner at one source path.
    ///
    /// # Errors
    /// Refuses unreadable rows or invalid captured records.
    pub fn contribution_changes_for(
        &self,
        commit: &StoredCommit,
        owner: &rift_protocol::identity::SymbolAddress,
        path: &str,
    ) -> Result<Vec<crate::ContributionRecord>, RiftError> {
        self.read_contribution_records(
            "SELECT record FROM @contribution_changes WHERE commit_row=?1 AND owner=?2 AND path=?3 ORDER BY position",
            params![commit.row, owner.to_string(), path],
        )
    }

    /// Reads the captured changes for one owner at every source path.
    ///
    /// # Errors
    /// Refuses unreadable rows or invalid captured records.
    pub fn contribution_changes_of(
        &self,
        commit: &StoredCommit,
        owner: &rift_protocol::identity::SymbolAddress,
    ) -> Result<Vec<crate::ContributionRecord>, RiftError> {
        self.read_contribution_records(
            "SELECT record FROM @contribution_changes WHERE commit_row=?1 AND owner=?2 ORDER BY position",
            params![commit.row, owner.to_string()],
        )
    }

    /// Reads distinct established owners across a commit.
    ///
    /// # Errors
    /// Refuses unreadable rows or invalid owner addresses.
    pub fn changed_owners(
        &self,
        commit: &StoredCommit,
    ) -> Result<Vec<rift_protocol::identity::SymbolAddress>, RiftError> {
        let owners: Vec<String> = timed(QUERY_OPERATION, || {
            self.scope.prepare(&self.connection,
                "SELECT DISTINCT owner FROM @contribution_changes WHERE commit_row=?1 AND owner IS NOT NULL ORDER BY owner")
                .and_then(|mut statement| statement.query_map(
                    params![commit.row], |row| row.get(0))?.collect())
                .map_err(|source| errors::history_store::database()
                    .operation("read changed owners").detail(source).error())
        })?;
        owners
            .into_iter()
            .map(|owner| rift_protocol::identity::SymbolAddress::parse(&owner))
            .collect()
    }

    fn read_contribution_records(
        &self,
        query: &str,
        values: impl rusqlite::Params,
    ) -> Result<Vec<crate::ContributionRecord>, RiftError> {
        let records: Vec<String> = timed(QUERY_OPERATION, || {
            self.scope
                .prepare(&self.connection, query)
                .and_then(|mut statement| statement.query_map(values, |row| row.get(0))?.collect())
                .map_err(|source| {
                    errors::history_store::database()
                        .operation("read contribution changes")
                        .detail(source)
                        .error()
                })
        })?;
        records
            .into_iter()
            .map(|record| {
                serde_json::from_str(&record).map_err(|source| {
                    errors::history_store::database()
                        .operation("decode contribution change")
                        .detail(source)
                        .error()
                })
            })
            .collect()
    }

    /// Visible source paths changed by this commit, in path order.
    ///
    /// # Errors
    /// Refuses unreadable or malformed stored comparison records.
    pub fn changed_paths(&self, commit: &StoredCommit) -> Result<Vec<String>, RiftError> {
        self.scope
            .prepare(
                &self.connection,
                "SELECT path FROM @changed_paths WHERE commit_row=?1 ORDER BY path",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(params![commit.row], |row| row.get(0))?
                    .collect()
            })
            .map_err(|source| {
                errors::history_store::database()
                    .operation("read changed paths")
                    .detail(source)
                    .error()
            })
    }

    /// The held commit no other held commit was compared with, newest first:
    /// the newest release a release chain starts at.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses the read.
    pub fn chain_head(&self) -> Result<Option<String>, RiftError> {
        timed(QUERY_OPERATION, || {
            self.scope
                .prepare(
                    &self.connection,
                    "SELECT id FROM @commits WHERE id NOT IN \
                 (SELECT base FROM @commits WHERE base IS NOT NULL) \
                 ORDER BY time DESC, id LIMIT 1",
                )
                .and_then(|mut statement| statement.query_row([], |row| row.get(0)).optional())
                .map_err(|source| {
                    errors::history_store::database()
                        .operation("read chain head")
                        .detail(source)
                        .error()
                })
        })
    }

    /// The ids of the commits whose message matches the full-text `query`,
    /// newest first.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `SQLite` refuses the query, a malformed
    /// full-text query included.
    pub fn search_messages(&self, query: &str) -> Result<Vec<String>, RiftError> {
        timed(QUERY_OPERATION, || {
            self.scope
                .prepare(
                    &self.connection,
                    "SELECT @commits.id FROM @commit_text \
                 JOIN @commits ON @commits.row = @commit_text.rowid \
                 WHERE @commit_text MATCH ?1 ORDER BY @commits.time DESC, @commits.id",
                )
                .and_then(|mut statement| {
                    statement
                        .query_map(params![query], |row| row.get(0))?
                        .collect()
                })
                .map_err(|source| {
                    errors::history_store::database()
                        .operation("search commit messages")
                        .detail(source)
                        .error()
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::fs::{File, TryLockError};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::Duration;

    use rift_error::errors;
    use rift_protocol::read::CommitAuthor;
    use rift_tracing::{MetricSeries, MetricSnapshot, ScopedRecorder, SeriesValue};
    use rusqlite::{Connection, ffi};

    use super::{QUERY_OPERATION, StoreSnapshots, timed};
    use crate::{CommitRecord, HistoryStore, StoreLocation};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const SHORT_BUSY_TIMEOUT: Duration = Duration::from_millis(1);
    const GATE_TIMEOUT: Duration = Duration::from_secs(10);

    enum OpenGate {
        Hold {
            ready: Sender<()>,
            release: Receiver<()>,
        },
        Wait(Sender<()>),
    }

    thread_local! {
        static OPEN_GATE: RefCell<Option<OpenGate>> = const { RefCell::new(None) };
    }

    pub(super) fn open_wait(prepare: bool) -> Duration {
        if prepare && OPEN_GATE.with_borrow(|gate| matches!(gate, Some(OpenGate::Wait(_)))) {
            SHORT_BUSY_TIMEOUT
        } else {
            super::BUSY_TIMEOUT
        }
    }

    pub(super) fn report_open_wait(file: &File) {
        OPEN_GATE.with_borrow(|gate| {
            if let Some(OpenGate::Wait(waiting)) = gate {
                assert!(matches!(file.try_lock(), Err(TryLockError::WouldBlock)));
                waiting.send(()).expect("report the waiting opener");
            }
        });
    }

    pub(super) fn gate_wal_commit(connection: &mut Connection) {
        let hold = OPEN_GATE.with_borrow_mut(|gate| {
            if matches!(gate, Some(OpenGate::Hold { .. })) {
                gate.take()
            } else {
                None
            }
        });
        if let Some(OpenGate::Hold { ready, release }) = hold {
            let mut gate = Some((ready, release));
            // SQLite calls this after taking the exclusive rollback-journal lock
            // and before committing the new database header.
            connection
                .commit_hook(Some(move || {
                    gate.take().is_some_and(|(ready, release)| {
                        ready.send(()).is_err() || release.recv_timeout(GATE_TIMEOUT).is_err()
                    })
                }))
                .expect("install the WAL commit gate");
        }
    }

    #[test]
    fn concurrent_repository_openers_wait_for_a_held_wal_switch() -> TestResult {
        let repo = tempfile::tempdir()?;
        let root = repo.path();
        std::thread::scope(|threads| -> TestResult {
            let (ready, held) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let first = threads.spawn(move || {
                OPEN_GATE.replace(Some(OpenGate::Hold {
                    ready,
                    release: released,
                }));
                HistoryStore::open(&StoreLocation::repository(root, "first"))
            });
            held.recv_timeout(GATE_TIMEOUT)?;

            let (waiting, waits) = mpsc::channel();
            let others: Vec<_> = (0..5)
                .map(|index| {
                    let waiting = waiting.clone();
                    threads.spawn(move || {
                        OPEN_GATE.replace(Some(OpenGate::Wait(waiting)));
                        let result = HistoryStore::open(&StoreLocation::repository(
                            root,
                            &format!("scope-{index}"),
                        ));
                        OPEN_GATE.replace(None);
                        result
                    })
                })
                .collect();
            drop(waiting);
            let waited = (0..others.len()).try_for_each(|_| waits.recv_timeout(GATE_TIMEOUT));
            if waited.is_ok() {
                std::thread::sleep(SHORT_BUSY_TIMEOUT * 2);
            }
            release.send(())?;

            let first = first.join().expect("first opener")?;
            for other in others {
                assert!(
                    other
                        .join()
                        .expect("waiting opener")?
                        .location()
                        .has_scope()?
                );
            }
            waited?;
            let connection = first.reader().connect()?;
            let mode: String =
                connection
                    .connection()
                    .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
            assert_eq!(mode, "wal");
            Ok(())
        })
    }

    /// One commit with no changed path, rename, move, or declaration: writing it new runs
    /// four statements, the held read, the delete of a recorded failure, and the two inserts.
    fn bare_commit(id: &str) -> CommitRecord {
        CommitRecord {
            id: id.to_owned(),
            base: None,
            boundary: false,
            complete: true,
            author: CommitAuthor {
                name: "Rift Fixture".to_owned(),
                email: "fixture@rift.invalid".to_owned(),
            },
            committed_at: "2026-01-01T00:00:00+00:00".to_owned(),
            time: 0,
            message: "Bare commit".to_owned(),
            paths: Vec::new(),
            contributions: Vec::new(),
        }
    }

    #[test]
    fn adding_history_publications_preserves_existing_commits() -> TestResult {
        let folder = tempfile::tempdir()?;
        let location = StoreLocation::new(folder.path(), "aa");
        {
            let store = HistoryStore::open(&location)?;
            let mut filler = store.filler()?.ok_or("missing filler")?;
            filler.write_batch(&[bare_commit("c1")])?;
            filler
                .connection()
                .execute_batch("DROP TABLE publication")?;
        }
        let snapshots = StoreSnapshots::default();
        let store = HistoryStore::open(&location)?;
        let saved = snapshots.read(&store.reader(), |snapshot, _| snapshot.commit("c1"))?;
        assert!(saved.is_some());
        assert_eq!(snapshots.publication()?.1, 0);
        drop(snapshots);
        let filler = store.filler()?.ok_or("missing filler")?;
        filler
            .connection()
            .execute_batch("UPDATE publication SET generation=-1")?;
        let invalid = StoreSnapshots::default();
        invalid.read(&store.reader(), |snapshot, _| snapshot.commit("c1"))?;
        assert!(invalid.publication().is_err());
        Ok(())
    }

    #[test]
    fn history_publications_follow_the_snapshot_across_fill_and_trim() -> TestResult {
        let folder = tempfile::tempdir()?;
        let location = StoreLocation::repository(&folder.path().canonicalize()?, "aa");
        let store = HistoryStore::open(&location)?;
        let mut filler = store.filler()?.ok_or("missing filler")?;
        let capture = || -> Result<_, rift_error::RiftError> {
            let snapshots = StoreSnapshots::default();
            snapshots.read(&store.reader(), |snapshot, _| snapshot.commit("c1"))?;
            Ok(snapshots)
        };
        let empty = capture()?;
        filler.write_batch(&[bare_commit("c1")])?;
        let after_write = capture()?;
        filler.trim(&BTreeSet::new())?;
        let trimmed = capture()?;
        let (id, generation) = empty.publication()?;
        assert_eq!(after_write.publication()?, (id.clone(), generation + 1));
        assert_eq!(trimmed.publication()?, (id, generation + 2));
        Ok(())
    }

    #[test]
    fn commit_and_paths_share_the_snapshot_until_the_reader_drops() -> TestResult {
        let folder = tempfile::tempdir()?;
        let location = StoreLocation::repository(&folder.path().canonicalize()?, "aa");
        let store = HistoryStore::open(&location)?;
        let mut filler = store.filler()?.ok_or("missing filler")?;
        let reader = store.reader();
        let reads = reader.snapshot()?;
        let poll = reader.connect()?;

        let mut first = bare_commit("c1");
        first.paths.push("before.rs".to_owned());
        filler.write_batch(std::slice::from_ref(&first))?;
        let saved = reads.commit("c1")?.ok_or("missing commit")?;
        assert_eq!(poll.commit("c1")?, Some(saved.clone()));

        let mut next = bare_commit("c1");
        next.message = "New analysis".to_owned();
        next.paths.push("after.rs".to_owned());
        filler.write_batch(std::slice::from_ref(&next))?;
        assert_eq!(reads.changed_paths(&saved)?, first.paths);
        assert_eq!(reads.commit("c1")?, Some(saved));
        assert_eq!(
            poll.commit("c1")?.ok_or("missing replacement")?.message,
            next.message
        );

        drop(reads);
        let failed = StoreSnapshots::default();
        let error = failed.read(&reader, |snapshot, _| {
            snapshot.commit("c1")?;
            snapshot.search_messages("\"")
        });
        assert!(error.is_err());
        let busy = filler
            .connection()
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                row.get::<_, u32>(0)
            })?;
        assert_eq!(busy, 0, "dropping the snapshot lets the WAL reset");
        Ok(())
    }

    /// The count and sum of the histogram series `name` carries under exactly `labels`, or
    /// zeros when no point reached it.
    fn histogram(metrics: &MetricSnapshot, name: &str, labels: &[(&str, &str)]) -> (u64, f64) {
        match metrics.find(name, labels).map(MetricSeries::value) {
            Some(SeriesValue::Buckets { count, sum, .. }) => (*count, *sum),
            _ => (0, 0.0),
        }
    }

    /// The `db.client.operation.duration` points of the history operation `operation`
    /// that ended without a failure.
    fn operations(metrics: &MetricSnapshot, operation: &str) -> u64 {
        let labels = [
            ("db.system.name", "sqlite"),
            ("db.namespace", "history"),
            ("db.operation.name", operation),
        ];
        histogram(metrics, "db.client.operation.duration", &labels).0
    }

    /// The store records each open, batch, trim, and read as one operation, counts the
    /// statements each write transaction ran, and reports its file size while its filler
    /// lives.
    #[test]
    fn the_store_records_its_operations_statements_and_file_size() -> TestResult {
        let (recorder, _drain) = ScopedRecorder::builder().install()?;
        let folder = tempfile::tempdir()?;
        let store = HistoryStore::open(&StoreLocation::new(folder.path(), "aa"))?;
        let mut filler = store.filler()?.ok_or("the first filler takes the lock")?;
        let statements = [("db.namespace", "history")];
        let counted = |metrics: &MetricSnapshot| {
            histogram(metrics, "sqlite.transaction.statement.count", &statements)
        };

        filler.write_batch(&[bare_commit("c1")])?;
        let written = recorder.metrics();
        filler.write_batch(&[bare_commit("c1")])?;
        let replaced = recorder.metrics();
        let trimmed_count = filler.trim(&BTreeSet::new())?;
        let trimmed = recorder.metrics();
        store.reader().connect()?.held()?;
        let read = recorder.metrics();

        assert_eq!(
            counted(&written),
            (1, 5.0),
            "a held read, a delete, two inserts and publication"
        );
        assert_eq!(
            counted(&replaced),
            (2, 14.0),
            "a held read, five deletes, two inserts and publication more"
        );
        assert_eq!(trimmed_count, 1);
        assert_eq!(
            counted(&trimmed),
            (3, 21.0),
            "two reads, four deletes and publication more"
        );
        assert_eq!(
            operations(&read, "connect"),
            3,
            "the store, the filler, the reader"
        );
        assert_eq!(operations(&read, "insert"), 2);
        assert_eq!(operations(&read, "trim"), 1);
        assert_eq!(operations(&read, "query"), 1);
        let database_file = [
            ("db.namespace", "history"),
            ("sqlite.file.type", "database"),
        ];
        assert!(
            matches!(
                read.find("sqlite.file.size", &database_file).map(MetricSeries::value),
                Some(SeriesValue::Sum(size)) if *size > 0.0
            ),
            "{read:?}"
        );
        drop(filler);
        assert!(
            recorder
                .metrics()
                .find("sqlite.file.size", &database_file)
                .is_none(),
            "a dropped filler reports no size"
        );
        Ok(())
    }

    /// A refused operation whose source chain carries `SQLite`'s busy result records the
    /// code as `db.response.status_code`; one without a `SQLite` cause records `_OTHER`
    /// alone.
    #[test]
    fn a_refused_operation_records_the_sqlite_result_its_refusal_carries() -> TestResult {
        let (recorder, _drain) = ScopedRecorder::builder().install()?;

        let busy = timed(QUERY_OPERATION, || -> Result<(), _> {
            errors::history_store::database()
                .operation("read held commits")
                .detail(failure(ffi::SQLITE_BUSY))
                .fail()
        });
        let other = timed(QUERY_OPERATION, || -> Result<(), _> {
            errors::history_store::database()
                .operation("read held commits")
                .detail(std::io::Error::other("not a database failure"))
                .fail()
        });
        let metrics = recorder.metrics();

        assert!(busy.is_err() && other.is_err());
        let refused = |status: Option<&'static str>| {
            let mut labels = vec![
                ("db.system.name", "sqlite"),
                ("db.namespace", "history"),
                ("db.operation.name", "query"),
                ("error.type", "_OTHER"),
            ];
            labels.extend(status.map(|code| ("db.response.status_code", code)));
            histogram(&metrics, "db.client.operation.duration", &labels).0
        };
        assert_eq!(refused(Some("5")), 1, "{metrics:?}");
        assert_eq!(refused(None), 1, "{metrics:?}");
        Ok(())
    }

    /// Another writer of the store's database file in this process holds its write
    /// transaction while the filler's batch begins. The filler's connection gives up after
    /// a 10 ms busy wait, far less than the other writer holds the file, so a batch that
    /// met the write lock in `SQLite` would fail busy; the batch waits for the file's write
    /// turn instead, and commits once the other writer commits.
    #[test]
    fn a_batch_waits_for_another_writer_of_the_file() -> TestResult {
        let folder = tempfile::tempdir()?;
        let location = StoreLocation::repository(folder.path(), "aa");
        let store = HistoryStore::open(&location)?;
        let mut filler = store.filler()?.ok_or("the first filler takes the lock")?;
        filler
            .connection()
            .busy_timeout(std::time::Duration::from_millis(10))?;
        let database = location.database();
        let mut other = rusqlite::Connection::open(&database)?;
        let turn = rift_core::write_turn(&database);
        let held = turn.blocking_lock();
        let writing = other.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        writing.execute_batch("CREATE TABLE other_writer(value INTEGER)")?;

        let (started, start) = std::sync::mpsc::channel();
        let batch = std::thread::spawn(move || {
            started.send(()).ok();
            filler.write_batch(&[bare_commit("c1")]).map(|()| filler)
        });
        start.recv()?;
        // The other writer keeps the file twenty times the filler's busy wait.
        std::thread::sleep(std::time::Duration::from_millis(200));
        writing.commit()?;
        drop(held);
        let filler = batch.join().map_err(|_| "the batch panicked")??;

        assert!(filler.held()?.contains_key("c1"));
        Ok(())
    }

    fn failure(code: std::ffi::c_int) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(ffi::Error::new(code), None)
    }
}
