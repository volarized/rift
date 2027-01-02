//! Collect linked stores after Git removes their registrations.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use rift_index::repository_generation::{linked_numbers, linked_store_key};

const ENTRIES_PER_PASS: usize = 512;

pub(crate) async fn clean(common: &Path) {
    let common = common.to_owned();
    let _ =
        tokio::task::spawn_blocking(move || sweep(&common, Some(ENTRIES_PER_PASS), &|_| {})).await;
}

fn directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.is_dir() && !link(&meta))
}

fn link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        meta.is_symlink() || (meta.is_file() && meta.nlink() != 1)
    }
}

/// An explicit prune visits every registration. Startup limits the entire pass.
/// Both inspect a bounded number of files before removing a store.
pub(crate) fn prune(common: &Path, action: &dyn Fn(&'static str)) -> io::Result<()> {
    sweep(common, None, action)
}

fn sweep(
    common: &Path,
    mut budget: Option<usize>,
    action: &dyn Fn(&'static str),
) -> io::Result<()> {
    let state = common.join(rift_core::constants::RIFT_STATE_DIRECTORY);
    let linked = state.join("linked");
    let worktrees = common.join("worktrees");
    if !directory(&state)
        || !directory(&linked)
        || (worktrees.try_exists()? && !directory(&worktrees))
    {
        return Ok(());
    }
    let mut announced = false;
    for admin in fs::read_dir(linked)? {
        if let Some(left) = &mut budget {
            spend(left)?;
        }
        let admin = admin?;
        if !directory(&admin.path()) {
            continue;
        }
        let git = worktrees.join(admin.file_name());
        let mut collected = false;
        for store in fs::read_dir(admin.path())? {
            if let Some(left) = &mut budget {
                spend(left)?;
            }
            let store = store?;
            let Some(key) = linked_store_key(&store.file_name()) else {
                continue;
            };
            if directory(&store.path()) && gone(&git, key) {
                if !announced {
                    action("removing data from deleted worktrees");
                    announced = true;
                }
                let mut limit = ENTRIES_PER_PASS;
                let left = budget.as_mut().unwrap_or(&mut limit);
                collected |= collect(&store.path(), &git, key, left).is_ok();
            }
        }
        if collected {
            let _ = fs::remove_dir(admin.path());
        }
    }
    Ok(())
}

fn spend(left: &mut usize) -> io::Result<()> {
    *left = left
        .checked_sub(1)
        .ok_or_else(|| io::Error::other("linked cleanup budget exhausted"))?;
    Ok(())
}

// The checkout itself may be offline or locked. Only Git's registration counts.
fn gone(git: &Path, key: u128) -> bool {
    match git.symlink_metadata() {
        Ok(meta) if meta.is_dir() && !link(&meta) => {
            linked_numbers(git).is_ok_and(|current| current != key)
        }
        Err(error) => error.kind() == io::ErrorKind::NotFound,
        _ => false,
    }
}

fn collect(store: &Path, git: &Path, key: u128, left: &mut usize) -> io::Result<()> {
    let path = store.join("active");
    let lease = crate::election::open_regular_file(&path)?;
    lease.try_lock()?;
    // Check both names under the exclusive lock. An opener checks the same
    // file after taking its shared lock, including if this pass just unlinked it.
    if !gone(git, key)
        || same_file::Handle::from_file(lease.try_clone()?)? != same_file::Handle::from_path(&path)?
    {
        return Err(io::Error::other("linked store changed during collection"));
    }
    let mut plan = Removal::default();
    plan.inspect(store, left, true)?;
    for file in plan.files {
        fs::remove_file(file)?;
    }
    for folder in plan.owners {
        fs::remove_dir(folder)?;
    }
    fs::remove_file(path)?;
    drop(lease);
    fs::remove_dir(store)
}

// Inspect the whole store before unlinking anything. Leave an unfamiliar
// store intact, including a known file next to an unknown one.
#[derive(Default)]
struct Removal {
    files: Vec<PathBuf>,
    owners: Vec<PathBuf>,
    locks: Vec<File>,
}

impl Removal {
    fn inspect(&mut self, store: &Path, left: &mut usize, root: bool) -> io::Result<()> {
        for entry in fs::read_dir(store)? {
            spend(left)?;
            let entry = entry?;
            let path = entry.path();
            let meta = path.symlink_metadata()?;
            if link(&meta) {
                return Err(io::Error::other("link in linked store"));
            }
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| io::Error::other("unknown store entry"))?;
            if root && meta.is_dir() && owner_directory(name) {
                self.inspect(&path, left, false)?;
                self.owners.push(path);
                continue;
            }
            if !meta.is_file() {
                return Err(io::Error::other("unexpected linked store entry"));
            }
            match name {
                "active" if root && meta.len() == 0 => continue,
                "owners.db" | "owners.db-journal" | "owners.db-wal" | "owners.db-shm" if root => {}
                "server.lock" | "server.stop" | "index-sync.lock" | "server.stderr"
                | "index-sync.log" => {
                    self.locks.push(exclusive(&path)?);
                }
                "server.pid"
                | "server.json"
                | "index-counts.json"
                | "tree-origin"
                | "tree-serial"
                | "metrics"
                | "metrics-wal"
                | "metrics-shm"
                | "metrics-journal"
                | "metrics.damaged"
                | "metrics.damaged-wal"
                | "metrics.damaged-shm" => {}
                _ => return Err(io::Error::other("unknown file in linked store")),
            }
            self.files.push(path);
        }
        Ok(())
    }
}

fn owner_directory(name: &str) -> bool {
    name.split_once('-').is_some_and(|(origin, id)| {
        origin.len() == 16
            && origin
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && !id.starts_with('0')
            && id.parse::<i64>().is_ok_and(|id| id > 0)
    })
}

// A detached child can keep its redirected output beyond the launching
// process's lease. Never unlink the destination while it is still writing.
fn exclusive(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
        crate::election::server_file_options()
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(path)?
    };
    #[cfg(unix)]
    let file = crate::election::open_regular_file(path)?;
    file.try_lock()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_index::repository_generation::lease_linked_store;

    #[tokio::test]
    async fn startup_reclaims_only_closed_orphans() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let common = directory.path();
        let linked = common.join(".rift/linked");
        let register = |name: &str| -> io::Result<PathBuf> {
            let git = common.join("worktrees").join(name);
            fs::create_dir_all(&git)?;
            fs::write(git.join("commondir"), "../..")?;
            let store =
                linked
                    .join(name)
                    .join(format!("{:032x}-{:032x}", linked_numbers(&git)?, 1));
            drop(lease_linked_store(&store, true)?);
            Ok(store)
        };
        let store = register("agent-a")?;
        let metrics = store.join("metrics");
        fs::write(&metrics, "records")?;
        clean(common).await;
        assert_eq!(fs::read_to_string(&metrics)?, "records");
        let reader =
            rift_tracing::LogReader::new(&metrics).with_lease(lease_linked_store(&store, false)?);
        fs::remove_dir_all(common.join("worktrees/agent-a"))?;
        clean(common).await;
        prune(common, &|_| {})?;
        assert_eq!(fs::read_to_string(reader.path())?, "records");
        drop(reader);
        let current = register("codex-1")?;
        clean(common).await;
        let kept = fs::read_dir(linked)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        assert_eq!(kept, [current.parent().expect("registered checkout")]);
        assert!(current.join("active").is_file());
        Ok(())
    }
}
