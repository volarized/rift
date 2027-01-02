//! Native watch registration for an index supervisor.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
use notify::Watcher as _;
use notify::{Error, Event, RecursiveMode, Result};

use super::WatchRoots;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod inotify;

/// Keeps the native watch running until the index supervisor releases it.
pub(crate) enum WorkspaceWatcher {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    Inotify { _additions: inotify::Additions },
    Native {
        _watcher: notify::RecommendedWatcher,
    },
}

impl WorkspaceWatcher {
    pub(super) fn start(
        roots: &WatchRoots,
        report: impl Fn(Result<Event>) + Send + Sync + 'static,
    ) -> Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            Ok(Self::Inotify {
                _additions: inotify::start(roots, report)?,
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let mut watcher = notify::recommended_watcher(report)?;
            // On macOS, one commit creates one stream over all paths.
            let mut paths = watcher.paths_mut();
            register_roots(roots, |path, mode, required| {
                register(path, required, |path| paths.add(path, mode)).map(|_| ())
            })?;
            paths.commit()?;
            Ok(Self::Native { _watcher: watcher })
        }
    }

    pub(super) fn unwatched() -> Result<Self> {
        Ok(Self::Native {
            _watcher: notify::recommended_watcher(|_| {})?,
        })
    }
}

/// The workspace root is required. Git control paths can disappear with a checkout.
fn register_roots(
    roots: &WatchRoots,
    mut add: impl FnMut(&Path, RecursiveMode, bool) -> Result<()>,
) -> Result<()> {
    add(roots.canonical(), RecursiveMode::Recursive, true)?;
    // A linked worktree's branch file is in the Git directory it shares.
    let branches = roots.branches_outside_root();
    for (path, mode) in [
        (roots.git_directory.as_deref(), RecursiveMode::NonRecursive),
        (branches.as_deref(), RecursiveMode::Recursive),
        (
            roots.git_exclude.as_deref().and_then(Path::parent),
            RecursiveMode::NonRecursive,
        ),
    ] {
        if let Some(path) = path {
            match fs::metadata(path) {
                Ok(metadata) if metadata.is_dir() => add(path, mode, false)?,
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(Error::io(error).add_path(path.into())),
            }
        }
    }
    Ok(())
}

/// A closed child has no readable entries. Its parent reports when it opens.
/// A watch failure on a readable directory must still stop registration.
fn register(path: &Path, required: bool, add: impl FnOnce(&Path) -> Result<()>) -> Result<bool> {
    match add(path) {
        Ok(()) => Ok(true),
        Err(error) if !required && path_missing(path, &error) => Ok(false),
        #[cfg(any(target_os = "linux", target_os = "android"))]
        Err(error)
            if !required
                && matches!(&error.kind, notify::ErrorKind::Io(io) if io.kind() == ErrorKind::PermissionDenied)
                && rift_index::closed_folder(path) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn path_missing(path: &Path, error: &Error) -> bool {
    match &error.kind {
        notify::ErrorKind::Io(error) => error.kind() == ErrorKind::NotFound,
        // inotify reports this only for NotFound. FSEvents and ReadDirectoryChangesW
        // also use it when the path can't be opened. Windows can return Generic if
        // the path vanished before its initial directory and file tests.
        notify::ErrorKind::PathNotFound
            if cfg!(any(target_os = "linux", target_os = "android")) =>
        {
            true
        }
        notify::ErrorKind::PathNotFound => missing_metadata(path),
        notify::ErrorKind::Generic(message)
            if cfg!(windows)
                && message == "Input watch path is neither a file nor a directory." =>
        {
            missing_metadata(path)
        }
        _ => false,
    }
}

pub(super) fn missing_metadata(path: &Path) -> bool {
    fs::metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
}

/// Installs a watch before reading each directory's entries. A folder created after its
/// parent was listed then arrives as an event on that parent, even during setup.
#[cfg(any(test, target_os = "linux", target_os = "android"))]
fn register_tree(
    root: &Path,
    required: bool,
    mut add: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    // Events can name a directory since replaced by a file.
    match fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) if !required => return Ok(()),
        Ok(_) => return Err(Error::io(ErrorKind::NotADirectory.into()).add_path(root.into())),
        Err(error) if !required && error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::io(error).add_path(root.into())),
    }
    if !register(root, required, &mut add)? {
        return Ok(());
    }

    let mut entries = walkdir::WalkDir::new(root)
        .follow_links(true)
        .min_depth(1)
        .into_iter();
    while let Some(entry) = entries.next() {
        match entry {
            Ok(entry) if entry.file_type().is_dir() => {
                if !register(entry.path(), false, &mut add)? {
                    entries.skip_current_dir();
                }
            }
            Ok(_) => {}
            Err(error) if is_link_loop(&error) => {}
            Err(error)
                if (!required || error.depth() != 0)
                    && error.io_error().is_some_and(|io| {
                        io.kind() == ErrorKind::NotFound
                            || io.kind() == ErrorKind::PermissionDenied
                                && error.path().is_some_and(rift_index::closed_folder)
                    }) => {}
            Err(error) => {
                let path = error.path().unwrap_or(root).to_path_buf();
                let message = error.to_string();
                let error = error
                    .into_io_error()
                    .map_or_else(|| Error::generic(&message), Error::io);
                return Err(error.add_path(path));
            }
        }
    }
    Ok(())
}

#[cfg(any(test, target_os = "linux", target_os = "android"))]
fn is_link_loop(error: &walkdir::Error) -> bool {
    #[cfg(unix)]
    if error.io_error().and_then(std::io::Error::raw_os_error)
        == Some(nix::errno::Errno::ELOOP as i32)
    {
        return true;
    }
    error.loop_ancestor().is_some()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::io::ErrorKind;

    use notify::{Error, Result, Watcher as _};

    use super::{WatchRoots, register, register_roots, register_tree};

    #[test]
    fn watch_setup_skips_a_directory_removed_before_registration() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = &directory.path().join("workspace");
        let gone = root.join("gone");
        let kept = root.join("kept");
        let branch_files = directory.path().join("refs").join("heads");
        fs::create_dir_all(&gone)?;
        fs::create_dir_all(&branch_files)?;
        fs::create_dir(&kept)?;
        let mut roots = WatchRoots::at(root);
        roots.git_directory = Some(gone.clone());
        roots.git_common = Some(directory.path().to_path_buf());
        roots.git_exclude = Some(kept.join("exclude"));

        let mut watcher = notify::recommended_watcher(|_| {})?;
        let mut paths = watcher.paths_mut();
        let mut registered = BTreeSet::new();
        let mut removed = false;
        register_roots(&roots, |path, mode, required| {
            if register(path, required, |path| {
                if path == gone {
                    fs::remove_dir(path)?;
                    removed = true;
                }
                if path == branch_files {
                    // inotify can lose a directory while reading its metadata
                    // after the kernel accepted the watch.
                    fs::remove_dir(path)?;
                    fs::metadata(path)?;
                }
                paths.add(path, mode)
            })? {
                registered.insert(path.to_path_buf());
            }
            Ok(())
        })?;
        paths.commit()?;

        assert!(removed);
        assert!(!branch_files.exists());
        assert!(registered.contains(root));
        assert!(registered.contains(&kept));
        Ok(())
    }

    #[tokio::test]
    async fn removal_while_the_watcher_adds_the_root_ends_registration()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::validation::{
            IndexValidation, PendingWatcher, accept_rebuild, unwatched, workspace_watch_error,
        };
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("agent-a");
        fs::create_dir(&root)?;
        let (validation, _events) = IndexValidation::new(100);
        let pending = PendingWatcher::start(
            &root,
            &validation,
            |root: &std::path::Path, validation: &std::sync::Arc<IndexValidation>| {
                register_tree(root, true, |path| {
                    fs::remove_dir(path)?;
                    fs::metadata(path).map(|_| ()).map_err(Error::io_watch)
                })
                .map_err(|error| workspace_watch_error(&error))?;
                unwatched(root, validation)
            },
        );
        let lanes = crate::blocking::WorkerLanes::isolated(1);
        assert!(pending.settle(&lanes, &validation).await.is_none());
        accept_rebuild(&validation)?;
        assert!(validation.cancellation.is_cancelled());
        Ok(())
    }

    #[test]
    fn watch_setup_refuses_a_missing_root_and_other_registration_errors() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("root");
        fs::create_dir(&root)?;
        let error = register_tree(&root, true, |path| {
            fs::remove_dir(path)?;
            Err(Error::path_not_found())
        })
        .expect_err("the workspace root is required");
        assert!(matches!(error.kind, notify::ErrorKind::PathNotFound));

        fs::create_dir(&root)?;
        fs::create_dir(root.join("child"))?;
        let child_error = |error: fn() -> notify::ErrorKind| {
            register_tree(&root, true, |path| {
                if path == root {
                    Ok(())
                } else {
                    Err(Error::new(error()))
                }
            })
            .expect_err("a watch failure on a present directory must be reported")
        };
        let denied = child_error(|| notify::ErrorKind::Io(ErrorKind::PermissionDenied.into()));
        assert!(matches!(
            denied.kind,
            notify::ErrorKind::Io(error) if error.kind() == ErrorKind::PermissionDenied
        ));
        let limit = child_error(|| notify::ErrorKind::MaxFilesWatch);
        assert!(matches!(limit.kind, notify::ErrorKind::MaxFilesWatch));
        Ok(())
    }
}
