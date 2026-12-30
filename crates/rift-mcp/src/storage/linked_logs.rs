//! Log stores outside the two directories that Git removes with a linked checkout.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rift_core::constants::{METRICS_DATABASE_FILE_NAME, RIFT_STATE_DIRECTORY};
use rift_error::RiftError;

use super::database_failure;

const LOGS: &str = "linked-logs";
const LEASE: &str = "active";

/// Publish a random key in the private Git directory. NTFS may reuse the creation
/// time of a removed checkout. Readers never create a key, concurrent writers
/// read the winning file.
fn checkout_key(git: &Path, create: bool) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind, Read as _, Write as _};
    let path = git.join("rift-metrics-id");
    let read = || {
        let mut bytes = [0; 16];
        let mut file = std::fs::File::open(&path)?;
        file.read_exact(&mut bytes)?;
        Ok::<_, Error>(format!("id-{:032x}", u128::from_le_bytes(bytes)))
    };
    match read() {
        Err(error) if create && error.kind() == ErrorKind::NotFound => {}
        result => return result,
    }
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| Error::other(error.to_string()))?;
    let mut file = tempfile::NamedTempFile::new_in(git)?;
    file.write_all(&bytes)?;
    match file.persist_noclobber(&path) {
        Ok(file) => drop(file),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.error),
    }
    read()
}

/// Encode the relative project path without relying on the case rules of the
/// common Git directory. Keep each component below the filesystem name limit.
fn project_key(project: &Path) -> PathBuf {
    project
        .as_os_str()
        .as_encoded_bytes()
        .chunks(96)
        .map(|part| data_encoding::HEXLOWER.encode(part))
        .collect()
}

type Location = (PathBuf, Option<Arc<File>>);

/// A workspace within a checkout shares its checkout's key and lease, but keeps
/// its own project and owner folders.
pub(crate) fn locate(
    repository: Option<&rift_history::Repository>,
    root: &Path,
    state: &Path,
    create: bool,
) -> Result<Location, RiftError> {
    let Some(repository) = repository else {
        return Ok((state.to_path_buf(), None));
    };
    let git = repository.administrative_directory();
    if git == repository.common_directory() {
        return Ok((state.to_path_buf(), None));
    }
    let failed = |error| database_failure(METRICS_DATABASE_FILE_NAME, state, error);
    let name = git
        .file_name()
        .ok_or_else(|| failed(std::io::Error::other("missing worktree name")))?;
    let project = repository
        .root()
        .strip_prefix(repository.worktree_root())
        .map_err(|error| failed(std::io::Error::other(error)))?;
    // Owner directories are canonical, while the local state keeps the supplied root.
    let project_root = if state == root.join(RIFT_STATE_DIRECTORY) {
        root
    } else {
        repository.root()
    };
    let owner = state
        .strip_prefix(project_root)
        .map_err(|error| failed(std::io::Error::other(error)))?;
    let directory = repository
        .common_directory()
        .join(RIFT_STATE_DIRECTORY)
        .join(LOGS)
        .join(name);
    let key = checkout_key(git, create).map_err(failed)?;
    let checkout = directory.join(&key);
    let metrics = checkout.join(project_key(project)).join(owner);
    if create {
        fs::create_dir_all(&checkout).map_err(failed)?;
    }
    let lease = File::options()
        .read(true)
        .write(create)
        .create(create)
        .truncate(false)
        .open(checkout.join(LEASE))
        .map_err(failed)?;
    lease
        .try_lock_shared()
        .map_err(|error| failed(error.into()))?;
    // The checkout might have been removed while we waited to open its store.
    if checkout_key(git, false).map_err(failed)? != key {
        return Err(failed(io::Error::other(
            "the checkout changed while opening its logs",
        )));
    }
    if create {
        fs::create_dir_all(&metrics).map_err(failed)?;
    }
    Ok((metrics, Some(Arc::new(lease))))
}

/// Only Windows keeps linked worktree logs beyond checkout removal.
pub(crate) async fn clean_at_start(common: &Path) {
    if cfg!(windows) {
        let common = common.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || clean(&common)).await;
    }
}

/// Bound the work on a server start, even in a repository with many old checkouts.
/// Clean only generations with a recognized key and an exclusive lease. A live
/// checkout with a different key has replaced an earlier one under the same name.
fn clean(common: &Path) {
    const ENTRIES_PER_START: usize = 512;
    let logs = common.join(RIFT_STATE_DIRECTORY).join(LOGS);
    if !fs::symlink_metadata(&logs).is_ok_and(|entry| entry.is_dir()) {
        return;
    }
    let mut left = ENTRIES_PER_START;
    for admin in entries(&logs) {
        if left == 0 {
            break;
        }
        left -= 1;
        let Some(admin) = admin else { continue };
        let git = common.join("worktrees").join(admin.file_name());
        for generation in entries(&admin.path()) {
            if left == 0 {
                return;
            }
            left -= 1;
            let Some(generation) = generation else {
                continue;
            };
            let name = generation.file_name();
            let Some(key) = name.to_str().and_then(|name| name.strip_prefix("id-")) else {
                continue;
            };
            if key.len() != 32 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }
            let directory = generation.path();
            let Ok(lease) = File::options()
                .read(true)
                .write(true)
                .open(directory.join(LEASE))
            else {
                continue;
            };
            if lease.try_lock().is_err() {
                continue;
            }
            let gone = match checkout_key(&git, false) {
                Ok(current) => name != current.as_str(),
                Err(error) => {
                    error.kind() == io::ErrorKind::NotFound
                        && git.try_exists().is_ok_and(|exists| !exists)
                }
            };
            if gone && empty_store(&directory, &mut left).is_ok() {
                let _ = fs::remove_file(directory.join(LEASE));
                drop(lease);
                let _ = fs::remove_dir(&directory);
            }
        }
        let _ = fs::remove_dir(admin.path());
    }
}

fn entries(folder: &Path) -> impl Iterator<Item = Option<fs::DirEntry>> {
    fs::read_dir(folder).into_iter().flatten().map(|entry| {
        entry
            .ok()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
    })
}

/// Remove only the store's files. Leave links and unexpected files alone.
fn empty_store(directory: &Path, left: &mut usize) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        if name == LEASE {
            continue;
        }
        if *left == 0 {
            return Err(io::Error::other("log cleanup budget exhausted"));
        }
        *left -= 1;
        if kind.is_dir() {
            empty_store(&entry.path(), left)?;
            fs::remove_dir(entry.path())?;
        } else if kind.is_file()
            && matches!(
                name.to_str(),
                Some(
                    "metrics"
                        | "metrics-wal"
                        | "metrics-shm"
                        | "metrics.damaged"
                        | "metrics.damaged-wal"
                        | "metrics.damaged-shm"
                )
            )
        {
            fs::remove_file(entry.path())?;
        } else {
            return Err(io::Error::other("unknown file beside workspace logs"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_openers_share_one_key_until_git_recreates_the_checkout() -> io::Result<()> {
        let parent = tempfile::tempdir()?;
        let git = parent.path().join("agent-a");
        fs::create_dir(&git)?;
        assert_eq!(
            checkout_key(&git, false).expect_err("no key yet").kind(),
            io::ErrorKind::NotFound
        );
        let first = std::thread::scope(|scope| {
            let other = scope.spawn(|| checkout_key(&git, true));
            let first = checkout_key(&git, true)?;
            assert_eq!(other.join().expect("second opener")?, first);
            Ok::<_, io::Error>(first)
        })?;
        fs::write(git.join("gitdir"), "agent-a/.git")?;
        assert_eq!(checkout_key(&git, false)?, first);
        fs::remove_dir_all(&git)?;
        fs::create_dir(&git)?;
        assert_ne!(checkout_key(&git, true)?, first);
        Ok(())
    }

    #[test]
    fn project_keys_keep_case_on_a_case_insensitive_volume() {
        let key = |project: &str| {
            project_key(Path::new(project))
                .to_string_lossy()
                .to_lowercase()
        };
        assert_ne!(key("Docs"), key("docs"));
        assert_ne!(key("docs/api"), key("docsapi"));
    }

    #[test]
    fn startup_reclaims_only_closed_orphans() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let common = directory.path();
        let git = common.join("worktrees/agent-a");
        fs::create_dir_all(&git)?;
        let logs = common.join(".rift/linked-logs/agent-a");
        let store = logs.join(checkout_key(&git, true)?);
        fs::create_dir_all(store.join(".rift"))?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(store.join(LEASE))?;
        let metrics = store.join(".rift/metrics");
        fs::write(&metrics, "records")?;
        clean(common);
        assert_eq!(fs::read_to_string(&metrics)?, "records");
        lock.try_lock_shared()?;
        let reader = rift_tracing::LogReader::new(&metrics).with_lease(Some(Arc::new(lock)));
        fs::remove_dir_all(&git)?;
        clean(common);
        assert_eq!(fs::read_to_string(reader.path())?, "records");
        drop(reader);
        let other = common.join("worktrees/codex-1");
        fs::create_dir_all(&other)?;
        let current = logs.with_file_name("codex-1");
        let other_store = current.join(checkout_key(&other, true)?);
        fs::create_dir_all(&other_store)?;
        File::create(other_store.join(LEASE))?;
        clean(common);
        let kept = fs::read_dir(common.join(".rift/linked-logs"))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        assert_eq!(kept, [current]);
        Ok(())
    }
}
