//! Original bytes for local source resources, independent of syntax selection.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rift_core::{FileStat, GitBlobId};
use rift_error::{RiftError, errors};

use crate::{WorkspaceContentCache, WorkspaceIndexLimits, WorkspaceSourcePolicy};

/// Bounded immutable object bytes, shared independently of syntax and contributions.
#[derive(Debug, Default)]
pub(crate) struct ObjectBytes {
    entries: BTreeMap<GitBlobId, Arc<Vec<u8>>>,
    bytes: usize,
}

impl WorkspaceContentCache {
    /// Reads a resolved Git file or shares its immutable object bytes.
    ///
    /// The caller resolves access and entry modes before this lookup. Entry and retained-byte
    /// limits use the selected workspace's file-count and aggregate-byte bounds. A smaller
    /// selection trims the cache before reuse; outstanding readers retain their own bytes.
    ///
    /// # Errors
    /// Refuses unavailable objects and files above the selected per-file byte bound.
    pub fn git_source_bytes(
        &self,
        file: &rift_history::GitSourceFile,
        limits: WorkspaceIndexLimits,
    ) -> Result<Arc<Vec<u8>>, RiftError> {
        let mut held = lock(&self.object_bytes);
        held.trim(limits, 0, 0);
        if let Some(bytes) = held.entries.get(&file.blob()) {
            if bytes.len() > limits.file_bytes_max() {
                return Err(unavailable("source.file_bytes"));
            }
            return Ok(Arc::clone(bytes));
        }
        drop(held);
        let bytes = Arc::new(file.read_bytes(limits.file_bytes_max())?);
        let mut held = lock(&self.object_bytes);
        held.trim(limits, 0, 0);
        if let Some(shared) = held.entries.get(&file.blob()) {
            return Ok(Arc::clone(shared));
        }
        held.trim(limits, bytes.len(), 1);
        if bytes.len() <= limits.workspace_bytes_max() && limits.files_max() > 0 {
            held.bytes += bytes.len();
            held.entries.insert(file.blob(), Arc::clone(&bytes));
        }
        Ok(bytes)
    }
}

impl ObjectBytes {
    fn trim(&mut self, limits: WorkspaceIndexLimits, bytes: usize, entries: usize) {
        while self.bytes.saturating_add(bytes) > limits.workspace_bytes_max()
            || self.entries.len().saturating_add(entries) > limits.files_max()
        {
            let Some((_, removed)) = self.entries.pop_first() else {
                break;
            };
            self.bytes -= removed.len();
        }
    }
}

impl WorkspaceSourcePolicy {
    /// Reads original saved bytes from a visible regular file without following symlinks.
    ///
    /// File access is independent of language support and syntax admission. Directory handles
    /// keep traversal below the accepted root; the file's stat must remain stable during read.
    ///
    /// # Errors
    /// Refuses hidden paths, symlinks, unavailable files, concurrent writes and oversized files.
    pub fn source_bytes(&self, path: &str) -> Result<Vec<u8>, RiftError> {
        let limits = self.source_limits();
        if !rift_protocol::identity::source_unit_path_is_valid(path) {
            return Err(unavailable(path));
        }
        let absolute = self.source_root().join(path);
        if !self.visible(&absolute) {
            return Err(unavailable(path));
        }
        #[cfg(windows)]
        if path.contains(':') {
            return Err(unavailable(path));
        }
        // A filesystem alias must not bypass an exclusion written for the recorded name.
        let canonical = std::fs::canonicalize(&absolute).map_err(|error| storage(path, error))?;
        if canonical != absolute {
            return Err(unavailable(path));
        }
        let file = open_below(self.source_root(), path)?;
        let before = file.metadata().map_err(|error| storage(path, error))?;
        if !before.is_file() {
            return Err(unavailable(path));
        }
        let bytes = crate::workspace::read_file_bytes(&file, &absolute, limits)?;
        let after = file.metadata().map_err(|error| storage(path, error))?;
        if FileStat::of(&before) != FileStat::of(&after) {
            return Err(unavailable(path));
        }
        if bytes.len() > limits.file_bytes_max() {
            return Err(unavailable(path));
        }
        Ok(bytes)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_below(root: &Path, path: &str) -> Result<File, RiftError> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut directory = File::options()
        .read(true)
        .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).bits())
        .open(root)
        .map_err(|error| storage(path, error))?;
    let mut components = path.split('/').peekable();
    while let Some(component) = components.next() {
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
        let flags = if components.peek().is_some() {
            flags | OFlag::O_DIRECTORY
        } else {
            flags
        };
        let file = File::from(
            openat(&directory, component, flags, Mode::empty())
                .map_err(|error| storage(path, error))?,
        );
        if components.peek().is_none() {
            return Ok(file);
        }
        directory = file;
    }
    Err(unavailable(path))
}

#[cfg(windows)]
fn open_below(root: &Path, path: &str) -> Result<File, RiftError> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    // Denying delete sharing pins every opened parent against replacement during traversal.
    const SHARE_READ_WRITE: u32 = 3;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const REPARSE_POINT: u32 = 0x400;
    let mut parents = Vec::new();
    let mut absolute = root.to_path_buf();
    for component in std::iter::once("").chain(path.split('/')) {
        absolute.push(component);
        let file = File::options()
            .read(true)
            .share_mode(SHARE_READ_WRITE)
            .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
            .open(&absolute)
            .map_err(|error| storage(path, error))?;
        let metadata = file.metadata().map_err(|error| storage(path, error))?;
        if metadata.file_attributes() & REPARSE_POINT != 0 {
            return Err(unavailable(path));
        }
        parents.push(file);
    }
    parents.pop().ok_or_else(|| unavailable(path))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn open_below(_root: &Path, path: &str) -> Result<File, RiftError> {
    Err(unavailable(path))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unavailable(path: &str) -> RiftError {
    errors::server::read_source_unavailable().path(path).error()
}

fn storage(path: &str, error: impl std::fmt::Display) -> RiftError {
    errors::server::read_storage()
        .operation("read source bytes")
        .path(path)
        .io(error)
        .error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_history::fixture::{commit_all, init};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn file(root: &Path, path: &str) -> rift_history::GitSourceFile {
        rift_history::Repository::open(root)
            .expect("repository")
            .source_file(rift_history::GitSourceState::Index, None, path)
            .expect("stage zero file")
    }

    #[test]
    fn object_cache_bounds_do_not_release_readers_or_conflate_changed_objects() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        std::fs::write(root.join("first"), "first")?;
        std::fs::write(root.join("second"), "second")?;
        commit_all(root, "objects");
        let cache = WorkspaceContentCache::default();
        let limits = WorkspaceIndexLimits::new(1, 16, 16, 8, 8)?;
        let first = cache.git_source_bytes(&file(root, "first"), limits)?;
        let again = cache
            .clone()
            .git_source_bytes(&file(root, "first"), limits)?;
        assert!(Arc::ptr_eq(&first, &again));
        let second = cache.git_source_bytes(&file(root, "second"), limits)?;
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(&**first, b"first");
        let held = lock(&cache.object_bytes);
        assert_eq!(held.entries.len(), 1);
        assert_eq!(held.bytes, 6);
        drop(held);
        let lowered = WorkspaceIndexLimits::new(1, 4, 4, 8, 8)?;
        assert!(
            cache
                .git_source_bytes(&file(root, "second"), lowered)
                .is_err()
        );
        assert!(lock(&cache.object_bytes).entries.is_empty());
        let uncached = WorkspaceIndexLimits::new(1, 16, 4, 8, 8)?;
        assert_eq!(
            &**cache.git_source_bytes(&file(root, "first"), uncached)?,
            b"first"
        );
        assert!(lock(&cache.object_bytes).entries.is_empty());
        Ok(())
    }

    #[test]
    fn saved_access_enforces_file_bounds_and_recorded_unicode_paths() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let limits = WorkspaceIndexLimits::new(8, 4, 32, 8, 8)?;
        let policy = WorkspaceSourcePolicy::build(
            root,
            limits,
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )?;
        std::fs::write(root.join("cafe\u{301}.txt"), b"raw\0")?;
        std::fs::write(root.join("large"), b"large")?;
        std::fs::write(root.join("empty"), b"")?;
        assert_eq!(policy.source_bytes("cafe\u{301}.txt")?, b"raw\0");
        assert_eq!(policy.source_bytes("empty")?, b"");
        for path in ["large", "missing", "", "a//b", "../escape", ".git/config"] {
            assert!(policy.source_bytes(path).is_err(), "{path}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn saved_access_accepts_a_symlinked_root_and_refuses_a_linked_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("real");
        let alias = directory.path().join("alias");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("file"), "source bytes")?;
        std::os::unix::fs::symlink(&root, &alias)?;
        std::os::unix::fs::symlink("file", root.join("link"))?;
        let policy = WorkspaceSourcePolicy::for_source(
            &alias,
            WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            "file",
        )?;
        assert_eq!(policy.source_root(), root.canonicalize()?);
        assert_eq!(policy.source_bytes("file")?, b"source bytes");
        let linked = WorkspaceSourcePolicy::for_source(
            &alias,
            WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            "link",
        )?;
        assert!(linked.source_bytes("link").is_err());
        Ok(())
    }

    #[test]
    fn saved_aliases_cannot_bypass_source_exclusions() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::write(root.join("hidden"), "excluded bytes")?;
        std::fs::write(root.join("visible"), "visible bytes")?;
        let visibility = rift_core::SourceVisibility::new(Vec::new(), vec!["hidden".into()], true);
        let policy = WorkspaceSourcePolicy::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        assert!(
            policy.visible(&root.join("HIDDEN")),
            "written glob is case sensitive"
        );
        if root.join("HIDDEN").exists() {
            assert_eq!(std::fs::read(root.join("HIDDEN"))?, b"excluded bytes");
        }
        assert!(policy.source_bytes("HIDDEN").is_err());
        assert!(policy.source_bytes("hidden").is_err());
        assert_eq!(policy.source_bytes("visible")?, b"visible bytes");
        Ok(())
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use rift_core::{SourceVisibility, TextFileInclusion};

    #[test]
    fn one_source_keeps_workspace_ignore_precedence_without_visiting_unrelated_directories()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::create_dir_all(root.join("src/nested"))?;
        std::fs::create_dir(root.join("other"))?;
        std::fs::write(root.join(".gitignore"), "*.txt\n!src/kept.txt\n")?;
        std::fs::write(root.join("src/.gitignore"), "hidden.rs\n")?;
        std::fs::write(root.join("src/nested/.gitignore"), "*.rs\n!kept.rs\n")?;
        for path in [
            "src/kept.txt",
            "src/hidden.rs",
            "src/nested/kept.rs",
            "src/nested/hidden.rs",
        ] {
            std::fs::write(root.join(path), "bytes")?;
        }
        let limits = WorkspaceIndexLimits::default();
        let text = TextFileInclusion::default();
        for visibility in [
            SourceVisibility::default(),
            SourceVisibility::new(Vec::new(), vec!["src/nested/**".into()], true),
            SourceVisibility::default().with_force_include(vec!["src/hidden.rs".into()]),
        ] {
            let full = WorkspaceSourcePolicy::build(root, limits, &visibility, &text)?;
            for path in [
                "src/kept.txt",
                "src/hidden.rs",
                "src/nested/kept.rs",
                "src/nested/hidden.rs",
            ] {
                let selected =
                    WorkspaceSourcePolicy::for_source(root, limits, &visibility, &text, path)?;
                assert_eq!(
                    selected.visible(&root.join(path)),
                    full.visible(&root.join(path)),
                    "{path}"
                );
                assert!(!selected.visible(&root.join("other/file.rs")));
            }
        }
        std::fs::write(root.join("other/.gitignore"), [0xff])?;
        assert!(
            WorkspaceSourcePolicy::build(root, limits, &SourceVisibility::default(), &text)
                .is_err()
        );
        let selected = WorkspaceSourcePolicy::for_source(
            root,
            limits,
            &SourceVisibility::default(),
            &text,
            "src/kept.txt",
        )?;
        assert_eq!(selected.source_bytes("src/kept.txt")?, b"bytes");
        assert!(
            WorkspaceSourcePolicy::for_source(
                root,
                limits,
                &SourceVisibility::default(),
                &text,
                "../escape"
            )
            .is_err()
        );
        assert!(
            WorkspaceSourcePolicy::for_source(
                root,
                limits,
                &SourceVisibility::default(),
                &text,
                ".git/config"
            )
            .is_err()
        );
        Ok(())
    }
}
