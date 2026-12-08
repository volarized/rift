//! The one in-process write turn of each `SQLite` database file.
//!
//! `SQLite` admits one write transaction per database file at a time; a second
//! `BEGIN IMMEDIATE` waits in the connection's busy handler and fails with
//! `SQLITE_BUSY` once the busy timeout runs out. Several Rift stores share one file,
//! so writers in one process each take the file's turn before they begin a write
//! transaction: they queue here, however long the holder writes, and the busy
//! timeout bounds only a wait on another process.
//!
//! The turn is a `tokio` mutex, so an async writer awaits it with `lock` or
//! `lock_owned` and a blocking writer takes it with `blocking_lock`, which `tokio`
//! admits only outside an asynchronous execution context: on a `spawn_blocking` or
//! pool thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, PoisonError, Weak};

use tokio::sync::Mutex;

/// The turn of every database file a writer of this process holds a turn of.
static TURNS: LazyLock<std::sync::Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
    LazyLock::new(std::sync::Mutex::default);

/// The write turn of the database file at `database`: every caller naming the same file
/// in this process shares one turn while any of them keeps it. The file is named by its
/// folder's canonical path and its file name, so two spellings of one file share a turn
/// whether or not the file exists yet; a folder that cannot be resolved names the file by
/// `database` as given.
#[must_use]
pub fn write_turn(database: &Path) -> Arc<Mutex<()>> {
    let key = database
        .parent()
        .zip(database.file_name())
        .and_then(|(folder, name)| Some(std::fs::canonicalize(folder).ok()?.join(name)))
        .unwrap_or_else(|| database.to_path_buf());
    let mut turns = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(turn) = turns.get(&key).and_then(Weak::upgrade) {
        return turn;
    }
    turns.retain(|_, turn| turn.strong_count() > 0);
    let turn = Arc::new(Mutex::new(()));
    turns.insert(key, Arc::downgrade(&turn));
    turn
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::write_turn;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn two_spellings_of_one_file_share_its_turn() -> TestResult {
        let folder = tempfile_folder()?;
        let database = folder.join("index.db");
        let other_spelling = folder.join(".").join("index.db");

        let first = write_turn(&database);
        let second = write_turn(&other_spelling);
        let other_file = write_turn(&folder.join("other.db"));

        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &other_file));
        std::fs::remove_dir_all(&folder)?;
        Ok(())
    }

    fn tempfile_folder() -> std::io::Result<std::path::PathBuf> {
        let folder = std::env::temp_dir().join(format!("rift-write-turn-{}", std::process::id()));
        std::fs::create_dir_all(&folder)?;
        Ok(folder)
    }
}
