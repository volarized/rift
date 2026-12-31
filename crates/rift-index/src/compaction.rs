//! Maintenance uses its own WAL connection and yields to the file's writers.

use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode};

use crate::repository_content::{RepositoryContent, open_connection};

type Turn = tokio::sync::Mutex<()>;

/// Register before joining the write queue so a maintenance job that
/// acquires the turn in between also sees the request. The turn identifies
/// the database across handles and spellings of its path.
static WAITING: Mutex<Vec<Arc<Turn>>> = Mutex::new(Vec::new());

pub(crate) struct Waiting<'a>(&'a Arc<Turn>);

impl<'a> Waiting<'a> {
    pub(crate) fn new(turn: &'a Arc<Turn>) -> Self {
        WAITING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(turn));
        Self(turn)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = waiting.iter().position(|turn| Arc::ptr_eq(turn, self.0)) {
            waiting.swap_remove(index);
        }
    }
}

/// Each attempt starts from committed rows. Check for waiting writers inside
/// long statements too. An interrupted attempt rolls back and rejoins the
/// queue behind the publication, then reads the new head.
pub(crate) fn run<T>(
    path: &Path,
    mut work: impl FnMut(&mut Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let turn = rift_core::write_turn(path);
    loop {
        let _turn = turn.blocking_lock();
        let held = Arc::clone(&turn);
        let mut connection = open_connection(path, false)?;
        connection.progress_handler(
            1000,
            Some(move || {
                WAITING
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .any(|turn| Arc::ptr_eq(turn, &held))
            }),
        )?;
        match work(&mut connection) {
            Err(error) if error.sqlite_error_code() == Some(ErrorCode::OperationInterrupted) => {}
            result => return result,
        }
    }
}

/// Copy pages without holding a write turn. A concurrent reader or
/// writer leaves the remaining pages for a later checkpoint.
pub(crate) fn checkpoint(path: &Path) -> rusqlite::Result<bool> {
    let db = open_connection(path, false)?;
    db.busy_timeout(Duration::ZERO)?;
    if db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], pending)? {
        return Ok(true);
    }
    truncate_if_idle(path, &db)
}

fn pending(row: &rusqlite::Row<'_>) -> rusqlite::Result<bool> {
    Ok(row.get::<_, bool>(0)? || row.get::<_, i64>(1)? != row.get::<_, i64>(2)?)
}

/// A writer can append after the passive copy. Take an idle turn only
/// for the reset and verify under that turn that there is nothing to copy.
pub(crate) fn truncate_if_idle(path: &Path, db: &Connection) -> rusqlite::Result<bool> {
    let turn = rift_core::write_turn(path);
    let Ok(_idle) = turn.try_lock() else {
        return Ok(true);
    };
    if db.query_row("PRAGMA wal_checkpoint(NOOP)", [], pending)? {
        return Ok(true);
    }
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Idle,
    Running,
    Pending,
}

/// Coalesce threshold crossings while a worker is already folding the repository.
#[derive(Debug, Default)]
pub(crate) struct Folds {
    state: Mutex<State>,
    finished: Condvar,
}

impl Folds {
    pub(crate) fn schedule(store: &Arc<RepositoryContent>) {
        let mut state = store
            .folds
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(std::mem::replace(&mut *state, State::Pending), State::Idle) {
            let store = Arc::clone(store);
            if let Err(error) = std::thread::Builder::new()
                .name("index compact".into())
                .spawn(move || Self::fold(&store))
            {
                *state = State::Idle;
                rift_tracing::warn!(
                    component = "index",
                    operation = "repository.fold",
                    error = %error,
                    "could not start index compaction"
                );
            }
        }
    }

    fn fold(store: &RepositoryContent) {
        let mut state = store
            .folds
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while matches!(*state, State::Pending) {
            *state = State::Running;
            drop(state);
            if let Err(error) = run(&store.path, crate::repository_generation::compact_checkouts) {
                rift_tracing::warn!(
                    component = "index",
                    operation = "repository.fold",
                    error = %error,
                    "could not compact the checkout generations"
                );
            }
            state = store
                .folds
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
        }
        *state = State::Idle;
        store.folds.finished.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn wait(&self) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            self.finished
                .wait_while(state, |s| !matches!(s, State::Idle))
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{RepositoryContent, Waiting, run};

    #[test]
    fn maintenance_rolls_back_a_long_statement_and_retries_after_an_edit()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().canonicalize()?.join("index");
        let store = RepositoryContent::open(path.clone())?;
        let mut attempts = 0;
        run(&path, |db| {
            attempts += 1;
            let tx = db.transaction()?;
            tx.execute_batch("CREATE TABLE work(id INTEGER PRIMARY KEY)")?;
            let _waiting = (attempts == 1).then(|| Waiting::new(&store.writer));
            tx.execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<5000) INSERT INTO work SELECT i FROM n")?;
            tx.commit()
        })?;
        assert_eq!(attempts, 2);
        Ok(())
    }
}
