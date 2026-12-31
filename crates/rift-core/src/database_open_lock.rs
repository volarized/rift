use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

/// The companion file that serializes preparation of this database.
#[must_use]
pub fn database_open_lock_path(database: &Path) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(".lock");
    PathBuf::from(path)
}

/// Opens the companion lock file. Callers must lock the returned file before
/// opening SQLite to prepare the database. Closing it releases the lock.
///
/// # Errors
///
/// Returns an I/O error when the lock file cannot be opened or created.
pub fn open_database_lock_file(lock_path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
}
