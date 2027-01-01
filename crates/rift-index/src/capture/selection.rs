//! Metadata observations that invalidate a retained path selection.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};

use super::{CaptureBoundary, FileStat};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputKind {
    Directory,
    Policy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObservedValue {
    Missing,
    Directory,
    Metadata(FileStat),
}

impl ObservedValue {
    fn old_at(self, boundary: CaptureBoundary) -> bool {
        match self {
            Self::Metadata(stat) => boundary.proves_old_file(stat),
            Self::Missing | Self::Directory => true,
        }
    }
}

impl InputKind {
    fn read(self, path: &Path) -> Option<ObservedValue> {
        let read = match self {
            Self::Directory => fs::symlink_metadata(path),
            Self::Policy => fs::metadata(path),
        };
        match (self, read) {
            (Self::Directory, Ok(metadata)) if metadata.is_dir() => {
                Some(ObservedValue::Metadata(FileStat::of(&metadata)))
            }
            (Self::Policy, Ok(metadata)) if metadata.is_file() => {
                Some(ObservedValue::Metadata(FileStat::of(&metadata)))
            }
            (Self::Policy, Ok(metadata)) if metadata.is_dir() => Some(ObservedValue::Directory),
            (Self::Policy, Err(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Some(ObservedValue::Missing)
            }
            _ => None,
        }
    }
}

/// Bounded observations gathered by discovery; overflow disables selection reuse.
#[derive(Debug)]
pub(crate) struct DiscoveryInputs {
    maximum: usize,
    paths: Mutex<BTreeMap<PathBuf, (InputKind, ObservedValue)>>,
    valid: AtomicBool,
}

impl DiscoveryInputs {
    pub(crate) fn new(maximum: usize) -> Self {
        Self {
            maximum,
            paths: Mutex::new(BTreeMap::new()),
            valid: AtomicBool::new(true),
        }
    }

    pub(crate) fn directory(&self, path: &Path) {
        self.observe(path, InputKind::Directory);
    }

    /// Includes policy files the ignore walker can read before filtering entries.
    pub(crate) fn ignore_directory(&self, path: &Path) {
        self.directory(path);
        self.present_policy(&path.join(".gitignore"));
        let marker = path.join(".git");
        if !self.present_policy(&marker) {
            return;
        }
        if marker.is_dir() {
            self.policy(&marker.join("info/exclude"));
            self.policy(&marker.join("commondir"));
        } else if marker.is_file()
            && let Ok(repository) = rift_history::Repository::open(path)
        {
            self.policy(&repository.exclude_path());
            self.policy(&repository.index_lock_path().with_file_name("commondir"));
        }
    }

    /// Observes the `.git` file that keeps a walk out of the linked worktree at `path`. One
    /// that is no file any more can't be compared with what the walk read.
    pub(crate) fn linked_worktree(&self, path: &Path) {
        let marker = path.join(".git");
        self.policy(&marker);
        if !marker.is_file() {
            self.valid.store(false, Ordering::Relaxed);
        }
    }

    /// The observed parent directory detects an absent entry appearing. Existing links
    /// still record missing targets, since a target can appear outside that directory.
    fn present_policy(&self, path: &Path) -> bool {
        if !self.valid.load(Ordering::Relaxed) {
            return false;
        }
        match fs::symlink_metadata(path) {
            Ok(_) => {
                self.policy(path);
                true
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                false
            }
            // The walk reads nothing in a closed folder. Opening it moves the status change
            // time of the folder, which is observed too.
            #[cfg(unix)]
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => false,
            Err(_) => {
                self.valid.store(false, Ordering::Relaxed);
                false
            }
        }
    }

    pub(crate) fn policy(&self, path: &Path) {
        self.observe(path, InputKind::Policy);
    }

    fn observe(&self, path: &Path, kind: InputKind) {
        if !self.valid.load(Ordering::Relaxed) {
            return;
        }
        let Some(stat) = kind.read(path) else {
            // As in `present_policy`: the folder that closes this entry is observed itself.
            #[cfg(unix)]
            if super::in_closed_folder(path) {
                return;
            }
            self.valid.store(false, Ordering::Relaxed);
            return;
        };
        let mut paths = self
            .paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.valid.load(Ordering::Relaxed) {
            return;
        }
        if let Some(previous) = paths.get(path) {
            if *previous != (kind, stat) {
                self.valid.store(false, Ordering::Relaxed);
            }
            return;
        }
        if paths.len() >= self.maximum {
            self.valid.store(false, Ordering::Relaxed);
            return;
        }
        paths.insert(path.to_path_buf(), (kind, stat));
    }

    /// Ends the discovery: hands on what it observed, unless an observation failed.
    pub(crate) fn finish(&self) -> Option<Arc<SelectionInputs>> {
        if !self.valid.load(Ordering::Relaxed) {
            return None;
        }
        let mut paths = self
            .paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let paths = std::mem::take(&mut *paths);
        Some(Arc::new(SelectionInputs {
            paths: paths.into_iter().collect(),
        }))
    }
}

/// Directory and ignore-file metadata captured by one complete discovery, sorted by path.
#[derive(Clone, Debug)]
pub(crate) struct SelectionInputs {
    paths: Vec<(PathBuf, (InputKind, ObservedValue))>,
}

/// One observed folder an entry may have appeared in or left, with its metadata now.
#[derive(Debug)]
pub(crate) struct MovedFolder {
    path: PathBuf,
    observed: ObservedValue,
}

impl MovedFolder {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl SelectionInputs {
    /// The folders whose metadata moved since the discovery that began at `boundary`.
    ///
    /// Answers `None` when a policy file moved, a folder is gone, no boundary proves the
    /// other inputs, or `cancelled` fired.
    pub(crate) fn moved_folders(
        &self,
        boundary: Option<CaptureBoundary>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Option<Vec<MovedFolder>> {
        let boundary = boundary?;
        let moved = Mutex::new(Vec::new());
        let comparable = self.paths.par_iter().all(|(path, (kind, held))| {
            if cancelled() {
                return false;
            }
            let old = held.old_at(boundary);
            let observed = kind.read(path);
            if old && observed == Some(*held) {
                return true;
            }
            let (InputKind::Directory, Some(observed)) = (*kind, observed) else {
                return false;
            };
            moved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(MovedFolder {
                    path: path.clone(),
                    observed,
                });
            true
        });
        comparable.then(|| {
            moved
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }

    /// These inputs with each folder of `moved` as it is now.
    pub(crate) fn with_folders(&self, moved: &[MovedFolder]) -> Self {
        let mut inputs = self.clone();
        for folder in moved {
            if let Ok(position) = inputs.position(&folder.path)
                && let Some((_, (_, held))) = inputs.paths.get_mut(position)
            {
                *held = folder.observed;
            }
        }
        inputs
    }

    /// A named entry must still be the same kind and have the same identity and times.
    pub(crate) fn matches_entry(&self, path: &Path, metadata: &fs::Metadata) -> bool {
        self.position(path)
            .ok()
            .and_then(|position| self.paths.get(position))
            .is_some_and(|(_, (kind, held))| {
                let same_kind = match kind {
                    InputKind::Directory => metadata.is_dir(),
                    InputKind::Policy => metadata.is_file(),
                };
                same_kind && *held == ObservedValue::Metadata(FileStat::of(metadata))
            })
    }

    /// Every walked folder must still have the same entries. An edit of
    /// an ignore file can also change the selection without moving its parent.
    pub(crate) fn matches_below(&self, folder: &Path, boundary: CaptureBoundary) -> bool {
        let Ok(start) = self.position(folder) else {
            return false;
        };
        self.paths[start + 1..]
            .iter()
            .take_while(|(path, _)| path.starts_with(folder))
            .all(|(path, (kind, held))| held.old_at(boundary) && kind.read(path) == Some(*held))
    }

    /// Whether the discovery observed `path`, as a folder or as a policy file.
    pub(crate) fn observes(&self, path: &Path) -> bool {
        self.position(path).is_ok()
    }

    /// Whether the discovery walked the folder `path`.
    pub(crate) fn walked(&self, path: &Path) -> bool {
        self.position(path)
            .ok()
            .and_then(|position| self.paths.get(position))
            .is_some_and(|(_, (kind, _))| *kind == InputKind::Directory)
    }

    /// The folders the discovery walked.
    pub(crate) fn folders(&self) -> impl Iterator<Item = &Path> {
        self.paths
            .iter()
            .filter(|(_, (kind, _))| *kind == InputKind::Directory)
            .map(|(path, _)| path.as_path())
    }

    fn position(&self, path: &Path) -> Result<usize, usize> {
        self.paths
            .binary_search_by(|(held, _)| held.as_path().cmp(path))
    }
}

#[cfg(test)]
mod tests {
    use super::DiscoveryInputs;
    use std::fs;

    #[test]
    fn observation_overflow_disables_reuse_and_missing_policy_is_recorded() {
        let root = tempfile::tempdir().expect("workspace");
        let full = DiscoveryInputs::new(0);
        full.directory(root.path());
        full.directory(root.path());
        assert!(full.finish().is_none());
        let missing = DiscoveryInputs::new(2);
        let policy = root.path().join("missing");
        missing.policy(&policy);
        let missing = missing.finish().expect("absence is a policy observation");
        assert_eq!(missing.paths.len(), 1);
        fs::write(&policy, "new policy\n").expect("new policy");
        assert_ne!(
            missing.paths[0].1.0.read(&policy),
            Some(missing.paths[0].1.1)
        );
    }

    #[test]
    fn repeated_policy_observation_requires_matching_metadata() {
        let root = tempfile::tempdir().expect("workspace");
        let path = root.path().join(".gitignore");
        fs::write(&path, "old\n").expect("policy");
        let unchanged = DiscoveryInputs::new(2);
        unchanged.directory(root.path());
        unchanged.policy(&path);
        unchanged.policy(&path);
        assert_eq!(
            unchanged
                .finish()
                .expect("complete observations")
                .paths
                .len(),
            2
        );
        let moved = DiscoveryInputs::new(2);
        moved.policy(&path);
        fs::write(&path, "changed policy\n").expect("policy edit");
        moved.policy(&path);
        assert!(moved.finish().is_none());
    }
}
