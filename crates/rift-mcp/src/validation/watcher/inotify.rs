//! Register directories individually. Notify's recursive inotify registration stops
//! at the first directory it cannot add, including when a directory has disappeared.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use notify::event::{CreateKind, ModifyKind, RenameMode};
use notify::{Error, Event, EventKind, RecursiveMode, Result, Watcher as _};

use super::{WatchRoots, register, register_roots, register_tree};

/// Dropping the last sender stops registration and releases the watcher.
pub(super) type Additions = Arc<mpsc::Sender<Event>>;

pub(super) fn start(
    roots: &WatchRoots,
    report: impl Fn(Result<Event>) + Send + Sync + 'static,
) -> Result<Additions> {
    start_with(roots, report, |watcher, path| {
        watcher.watch(path, RecursiveMode::NonRecursive)
    })
}

fn start_with(
    roots: &WatchRoots,
    report: impl Fn(Result<Event>) + Send + Sync + 'static,
    mut add: impl FnMut(&mut notify::RecommendedWatcher, &Path) -> Result<()> + Send + 'static,
) -> Result<Additions> {
    let recursive = [
        Some(roots.canonical().to_path_buf()),
        roots.branches_outside_root(),
    ];
    let (additions, pending) = mpsc::channel();
    let additions = Arc::new(additions);
    let queue = Arc::downgrade(&additions);
    let report = Arc::new(report);
    let deliver = Arc::clone(&report);
    let mut watcher = notify::recommended_watcher(move |result| match result {
        Ok(event) if added_directory(&event, &recursive) => {
            if let Some(queue) = queue.upgrade() {
                let _ = queue.send(event);
            }
        }
        result => deliver(result),
    })?;
    register_roots(roots, |path, mode, required| {
        let add = |path: &Path| add(&mut watcher, path);
        if matches!(mode, RecursiveMode::Recursive) {
            register_tree(path, required, add)
        } else {
            register(path, required, add).map(|_| ())
        }
    })?;

    // A watch call waits for notify's event thread. Do it on a separate thread and
    // deliver the directory event after installing its watches, so the resulting
    // capture also sees edits made before those watches were in place.
    let remaining = Arc::downgrade(&additions);
    std::thread::Builder::new()
        .name("rift watch directories".into())
        .spawn(move || {
            while let Ok(event) = pending.recv() {
                if remaining.strong_count() == 0 {
                    break;
                }
                for path in &event.paths {
                    if let Err(error) = register_tree(path, false, |path| add(&mut watcher, path)) {
                        report(Err(error));
                    }
                }
                report(Ok(event));
            }
        })
        .map_err(Error::io)?;
    Ok(additions)
}

fn added_directory(event: &Event, recursive: &[Option<PathBuf>]) -> bool {
    match event.kind {
        EventKind::Create(CreateKind::Folder) => event
            .paths
            .iter()
            .any(|path| is_below_root(path, recursive)),
        // The parent also reports a permission change on a previously closed child.
        EventKind::Modify(ModifyKind::Name(RenameMode::To) | ModifyKind::Metadata(_)) => {
            event.paths.iter().any(|path| {
                is_below_root(path, recursive)
                    && fs::symlink_metadata(path).map_or_else(
                        |error| error.kind() != std::io::ErrorKind::NotFound,
                        |metadata| metadata.is_dir(),
                    )
            })
        }
        _ => false,
    }
}

fn is_below_root(path: &Path, recursive: &[Option<PathBuf>]) -> bool {
    recursive
        .iter()
        .flatten()
        .any(|root| path != root && path.starts_with(root))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn inotify_watches_recreated_and_new_directories_after_registration()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let roots = WatchRoots::resolve(directory.path())?;
        let root = roots.canonical();
        let gone = root.join("gone");
        let new = root.join("new");
        fs::create_dir(&gone)?;
        let outside = tempfile::tempdir()?;
        let incoming = root.join("incoming");
        let moving = outside.path().join("incoming");
        fs::create_dir_all(moving.join("vanishing"))?;
        fs::create_dir(moving.join("kept"))?;
        let (delivered, events) = mpsc::channel();

        let removed = gone.clone();
        let created = new.clone();
        let vanishing = incoming.join("vanishing");
        let mut once = true;
        let _watcher = start_with(
            &roots,
            move |event| {
                let _ = delivered.send(event);
            },
            move |watcher, path| {
                if once && path == removed {
                    once = false;
                    fs::remove_dir(path)?;
                    let result = watcher.watch(path, RecursiveMode::NonRecursive);
                    fs::create_dir(path)?;
                    fs::write(path.join("during.rs"), "pub struct During;")?;
                    fs::create_dir(&created)?;
                    result
                } else {
                    if path == vanishing {
                        fs::remove_dir(path)?;
                    }
                    watcher.watch(path, RecursiveMode::NonRecursive)
                }
            },
        )?;

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ready = std::collections::BTreeSet::new();
        while ready.len() < 2 {
            let event =
                events.recv_timeout(deadline.saturating_duration_since(Instant::now()))??;
            if event.kind == EventKind::Create(CreateKind::Folder) {
                for path in event.paths {
                    if path == gone || path == new {
                        ready.insert(path);
                    }
                }
            }
        }
        assert_eq!(
            fs::read_to_string(gone.join("during.rs"))?,
            "pub struct During;"
        );

        fs::rename(moving, &incoming)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let event =
                events.recv_timeout(deadline.saturating_duration_since(Instant::now()))??;
            if event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::To))
                && event.paths.contains(&incoming)
            {
                break;
            }
        }
        assert!(!incoming.join("vanishing").exists());
        let kept = incoming.join("kept");
        for path in [&gone, &new, &kept] {
            fs::write(path.join("after.rs"), "pub struct After;")?;
        }
        let expected = [gone, new, kept].map(|path| path.join("after.rs"));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut edits = std::collections::BTreeSet::new();
        while edits.len() < expected.len() {
            let event =
                events.recv_timeout(deadline.saturating_duration_since(Instant::now()))??;
            if event.kind == EventKind::Create(CreateKind::File) {
                for path in event.paths {
                    if expected.contains(&path) {
                        edits.insert(path);
                    }
                }
            }
        }
        Ok(())
    }
}
