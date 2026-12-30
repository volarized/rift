//! Original bytes for local source resources, independent of syntax selection.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rift_core::{FileStat, GitBlobId};
use rift_error::{RiftError, errors};

use crate::capture::RootIdentity;
use crate::{WorkspaceContentCache, WorkspaceIndexLimits, WorkspaceSourcePolicy};

/// Bounded immutable object bytes, shared independently of syntax and contributions.
#[derive(Debug, Default)]
pub(crate) struct ObjectBytes {
    entries: BTreeMap<GitBlobId, Arc<Vec<u8>>>,
    bytes: usize,
}

impl WorkspaceContentCache {
    /// Releases cached Git objects. Readers keep the objects they still use.
    pub fn clear_objects(&self) {
        let previous = std::mem::take(&mut *lock(&self.object_bytes));
        drop(previous);
    }

    /// Reads a resolved Git file or shares its immutable object bytes.
    ///
    /// The caller resolves access and entry modes before this lookup. Entry and retained-byte
    /// limits use the selected workspace's file-count and aggregate-byte bounds. A smaller
    /// selection trims the cache before reuse; outstanding readers retain their own bytes.
    /// Retained byte charges count buffer capacity, including reused Git tree allocations.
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
        held.trim(limits, bytes.capacity(), 1);
        if bytes.capacity() <= limits.workspace_bytes_max() && limits.files_max() > 0 {
            held.bytes += bytes.capacity();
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
            self.bytes -= removed.capacity();
        }
    }
}

/// A folder that this process may not look into.
#[derive(Debug)]
pub(crate) struct ClosedFolder {
    /// Its path in the project, as the caller wrote it.
    pub(crate) path: String,
    /// Whether the disk finds it by that path although it is stored under another one, as a disk
    /// that ignores letter case does.
    has_other_name: bool,
    reason: std::io::Error,
}

/// The first folder on the way to `path` below `root`, or the one at `path`, that lets this
/// process look at nothing in it.
pub(crate) fn closed_folder(root: &Path, path: &str) -> Option<ClosedFolder> {
    let ends = path.match_indices('/').map(|(end, _)| end);
    for end in ends.chain([path.len()]) {
        let folder = root.join(&path[..end]);
        if !std::fs::symlink_metadata(&folder).is_ok_and(|metadata| metadata.is_dir()) {
            return None;
        }
        if let Err(reason) = std::fs::symlink_metadata(folder.join("."))
            && reason.kind() == std::io::ErrorKind::PermissionDenied
        {
            let path = path[..end].to_owned();
            return Some(ClosedFolder {
                has_other_name: has_other_name(root, &path),
                path,
                reason,
            });
        }
    }
    None
}

/// Whether the entry that the disk finds at `path` below `root` is stored under another path.
/// Another Unicode form of the same name is no other name.
fn has_other_name(root: &Path, path: &str) -> bool {
    let Ok(canonical) = std::fs::canonicalize(root.join(path)) else {
        return false;
    };
    let stored = canonical.strip_prefix(root).ok().and_then(Path::to_str);
    let composed = stored.and_then(rift_core::composed);
    composed.as_deref().or(stored).map(Path::new) != Some(Path::new(path))
}

impl WorkspaceSourcePolicy {
    /// Refuses the source last selected by [`Self::select_source`] when this process may not look
    /// into a folder on the way to it. Whether the source exists is then not known, unless the
    /// folder is stored under another name: then nothing exists at the path of the source.
    ///
    /// # Errors
    /// Returns `read_permission_denied`, which names that folder, or `read_not_found`.
    pub fn check_folders(&self) -> Result<(), RiftError> {
        match &self.closed_folder {
            Some(folder) if folder.has_other_name => {
                Err(errors::server::read_not_found().path(&folder.path).error())
            }
            Some(folder) => Err(not_opened("folder", &folder.path, &folder.reason)),
            None => Ok(()),
        }
    }

    /// Reads original saved bytes from a visible regular file without following symlinks, with
    /// the stat record validated before and after the read.
    ///
    /// File access is independent of language support and syntax admission. Directory handles
    /// keep traversal below the accepted root. Canonical names, root and file identities,
    /// and file stat are validated against the opened handles before and after byte reads.
    ///
    /// # Errors
    /// Refuses hidden paths, symlinks, unavailable files, concurrent writes and oversized files.
    pub fn source_bytes(&self, path: &str) -> Result<(Vec<u8>, FileStat), RiftError> {
        self.source_bytes_with(path, &|| false, |_| {})
    }

    fn source_bytes_with(
        &self,
        path: &str,
        cancelled: &dyn Fn() -> bool,
        mut observe: impl FnMut(SourceReadStep),
    ) -> Result<(Vec<u8>, FileStat), RiftError> {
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
        validate_source_name(self, &absolute, path)?;
        let metadata =
            std::fs::symlink_metadata(&absolute).map_err(|error| unopened(path, error))?;
        if !metadata.is_file() {
            return Err(unavailable(path));
        }
        let stat = FileStat::of(&metadata);
        observe(SourceReadStep::Validated);
        let opened = open_below(self, path)?;
        observe(SourceReadStep::Opened);
        opened.validate(self, path, &absolute, stat)?;
        let reader = SourceReader {
            file: &opened.file,
            cancelled,
        };
        let bytes = crate::workspace::read_file_bytes(reader, &absolute, limits);
        if cancelled() {
            return errors::server::read_cancelled().fail();
        }
        let bytes = bytes?;
        observe(SourceReadStep::Read);
        opened.validate(self, path, &absolute, stat)?;
        if bytes.len() > limits.file_bytes_max() {
            return Err(unavailable(path));
        }
        Ok((bytes, stat))
    }

    /// The most pauses the reads of one request make for files that are being changed.
    pub const READ_PAUSES_MAX: u32 = 7;

    /// All pauses together stay far below the shortest deadline of a request.
    const READ_PAUSE: Duration = Duration::from_millis(20);

    /// As [`Self::source_bytes`], and again after a pause while the file is written or replaced:
    /// every try checks it anew. The reads of one request share the `pauses` they have left.
    ///
    /// # Errors
    /// As [`Self::source_bytes`]; `read_source_changing` when no pause is left.
    pub fn settled_source_bytes(
        &self,
        path: &str,
        pauses: &mut u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(Vec<u8>, FileStat), RiftError> {
        self.settled_source_bytes_with(path, pauses, cancelled, |_| {})
    }

    fn settled_source_bytes_with(
        &self,
        path: &str,
        pauses: &mut u32,
        cancelled: &dyn Fn() -> bool,
        mut observe: impl FnMut(SourceReadStep),
    ) -> Result<(Vec<u8>, FileStat), RiftError> {
        loop {
            match self.source_bytes_with(path, cancelled, &mut observe) {
                Err(error)
                    if *pauses > 0
                        && error.slug() == errors::server::read_source_changing::SLUG =>
                {
                    *pauses -= 1;
                    std::thread::sleep(Self::READ_PAUSE);
                }
                read => return read,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SourceReadStep {
    Validated,
    Opened,
    Read,
}

/// Keep the same bounded read as capture, checking the request between chunks.
struct SourceReader<'a> {
    file: &'a File,
    cancelled: &'a dyn Fn() -> bool,
}

impl std::io::Read for SourceReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if (self.cancelled)() {
            return Err(std::io::Error::other("source read cancelled"));
        }
        let size = buffer.len().min(64 * 1024);
        self.file.read(&mut buffer[..size])
    }
}

struct OpenedSource {
    root: RootIdentity,
    file: File,
    #[cfg(windows)]
    _parents: Vec<File>,
}

impl OpenedSource {
    fn validate(
        &self,
        policy: &WorkspaceSourcePolicy,
        path: &str,
        absolute: &Path,
        stat: FileStat,
    ) -> Result<(), RiftError> {
        validate_root(policy, &self.root, path)?;
        validate_source_name(policy, absolute, path)?;
        let held = same_file::Handle::from_file(
            self.file
                .try_clone()
                .map_err(|error| storage(path, error))?,
        )
        .map_err(|error| storage(path, error))?;
        let named_file = open_below(policy, path)?;
        let named = same_file::Handle::from_file(
            named_file
                .file
                .try_clone()
                .map_err(|error| storage(path, error))?,
        )
        .map_err(|error| storage(path, error))?;
        let metadata = self.file.metadata().map_err(|error| storage(path, error))?;
        let named_metadata = named_file
            .file
            .metadata()
            .map_err(|error| storage(path, error))?;
        if held != named
            || !metadata.is_file()
            || !named_metadata.is_file()
            || FileStat::of(&metadata) != stat
            || FileStat::of(&named_metadata) != stat
            || !policy.visible(absolute)
        {
            // Still a visible regular file: it was written or replaced since its first stat.
            if metadata.is_file() && named_metadata.is_file() && policy.visible(absolute) {
                return errors::server::read_source_changing().path(path).fail();
            }
            return Err(unavailable(path));
        }
        validate_source_name(policy, absolute, path)?;
        validate_root(policy, &self.root, path)
    }
}

fn validate_source_name(
    policy: &WorkspaceSourcePolicy,
    absolute: &Path,
    path: &str,
) -> Result<(), RiftError> {
    validate_source_name_with(policy.source_root(), absolute, path, |folder| {
        std::fs::read_dir(folder)
    })
    .map(|_| ())
}

fn validate_name(absolute: &Path, path: &str) -> Result<(), RiftError> {
    if std::fs::canonicalize(absolute).map_err(|error| storage(path, error))? != absolute {
        return Err(unavailable(path));
    }
    Ok(())
}

fn validate_source_name_with(
    root: &Path,
    absolute: &Path,
    path: &str,
    mut list: impl FnMut(&Path) -> std::io::Result<std::fs::ReadDir>,
) -> Result<std::path::PathBuf, RiftError> {
    let canonical = std::fs::canonicalize(absolute).map_err(|error| unopened(path, error))?;
    let relative = absolute.strip_prefix(root).map_err(|_| unavailable(path))?;
    let canonical = canonical
        .strip_prefix(root)
        .map_err(|_| unavailable(path))?;
    let mut resolved = canonical.components();
    let mut stored = root.to_path_buf();
    for component in relative.components() {
        let found = resolved.next().ok_or_else(|| unavailable(path))?;
        let name = component.as_os_str();
        if component == found {
            stored.push(name);
            continue;
        }
        if let std::path::Component::Normal(name) = component
            && !name.as_encoded_bytes().is_ascii()
            && let Some(text) = name.to_str()
        {
            // A differing Unicode name must identify one listed entry under both spellings.
            let composed = rift_core::composed(text);
            let wanted = composed.as_deref().unwrap_or(text);
            let mut selected = None;
            for entry in list(&stored).map_err(|error| unopened(path, error))? {
                let entry = entry.map_err(|error| storage(path, error))?;
                let listed = entry.file_name();
                let Some(listed_text) = listed.to_str() else {
                    continue;
                };
                let composed = rift_core::composed(listed_text);
                if composed.as_deref().unwrap_or(listed_text) != wanted {
                    continue;
                }
                if selected.is_some() {
                    return Err(unavailable(path));
                }
                selected = Some(listed);
            }
            let listed = selected.ok_or_else(|| unavailable(path))?;
            if listed.as_os_str() != name
                && listed.to_str().and_then(rift_core::composed).as_deref() != Some(text)
            {
                return Err(unavailable(path));
            }
            let listed_path = stored.join(&listed);
            let metadata =
                std::fs::symlink_metadata(&listed_path).map_err(|error| storage(path, error))?;
            if !(metadata.is_file() || metadata.is_dir())
                || !same_file::is_same_file(&listed_path, stored.join(name))
                    .map_err(|error| storage(path, error))?
            {
                return Err(unavailable(path));
            }
            stored.push(listed);
        } else {
            return Err(unavailable(path));
        }
    }
    if resolved.next().is_some() {
        return Err(unavailable(path));
    }
    Ok(stored)
}

fn validate_root(
    policy: &WorkspaceSourcePolicy,
    opened: &RootIdentity,
    path: &str,
) -> Result<(), RiftError> {
    let root = policy.source_root();
    validate_name(root, path)?;
    if opened != policy.source_root_identity() {
        return Err(unavailable(path));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn root_identity(root: &Path) -> Result<RootIdentity, RiftError> {
    validate_name(root, "source root")?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let file = {
        use nix::fcntl::OFlag;
        use std::os::unix::fs::OpenOptionsExt as _;
        File::options()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).bits())
            .open(root)
            .map_err(|error| storage("source root", error))?
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
        // Observe identity without preventing the workspace from moving between reads.
        let file = File::options()
            .read(true)
            .share_mode(7)
            .custom_flags(0x0020_0000 | 0x0200_0000)
            .open(root)
            .map_err(|error| storage("source root", error))?;
        let metadata = file
            .metadata()
            .map_err(|error| storage("source root", error))?;
        if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
            return Err(unavailable("source root"));
        }
        file
    };
    RootIdentity::from_file(file).map_err(|error| storage("source root", error))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn root_identity(_root: &Path) -> Result<RootIdentity, RiftError> {
    Err(unavailable("source root"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_below(policy: &WorkspaceSourcePolicy, path: &str) -> Result<OpenedSource, RiftError> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;
    use std::os::unix::fs::OpenOptionsExt as _;
    let root = policy.source_root();
    let mut directory = File::options()
        .read(true)
        .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).bits())
        .open(root)
        .map_err(|error| storage(path, error))?;
    let opened_root = RootIdentity::from_file(
        directory
            .try_clone()
            .map_err(|error| storage(path, error))?,
    )
    .map_err(|error| storage(path, error))?;
    validate_root(policy, &opened_root, path)?;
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
                .map_err(|error| unopened(path, error.into()))?,
        );
        if components.peek().is_none() {
            return Ok(OpenedSource {
                root: opened_root,
                file,
            });
        }
        directory = file;
    }
    Err(unavailable(path))
}

#[cfg(windows)]
fn open_below(policy: &WorkspaceSourcePolicy, path: &str) -> Result<OpenedSource, RiftError> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    // Denying delete sharing pins every opened parent against replacement during traversal.
    const SHARE_READ_WRITE: u32 = 3;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const REPARSE_POINT: u32 = 0x400;
    let root = policy.source_root();
    let mut parents = Vec::new();
    let mut opened_root = None;
    let mut absolute = root.to_path_buf();
    for component in std::iter::once("").chain(path.split('/')) {
        absolute.push(component);
        let file = File::options()
            .read(true)
            .share_mode(SHARE_READ_WRITE)
            .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
            .open(&absolute)
            .map_err(|error| unopened(path, error))?;
        let metadata = file.metadata().map_err(|error| storage(path, error))?;
        if metadata.file_attributes() & REPARSE_POINT != 0 {
            return Err(unavailable(path));
        }
        if opened_root.is_none() {
            let identity =
                RootIdentity::from_file(file.try_clone().map_err(|error| storage(path, error))?)
                    .map_err(|error| storage(path, error))?;
            validate_root(policy, &identity, path)?;
            opened_root = Some(identity);
        }
        parents.push(file);
    }
    Ok(OpenedSource {
        file: parents.pop().ok_or_else(|| unavailable(path))?,
        root: opened_root.ok_or_else(|| unavailable(path))?,
        _parents: parents,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn open_below(_policy: &WorkspaceSourcePolicy, path: &str) -> Result<OpenedSource, RiftError> {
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

/// Why the file at `path` was not opened: its permissions, or another failure of the system.
fn unopened(path: &str, error: std::io::Error) -> RiftError {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        return not_opened("file", path, &error);
    }
    storage(path, error)
}

fn not_opened(entry: &str, path: &str, reason: &std::io::Error) -> RiftError {
    errors::server::read_permission_denied()
        .entry(entry)
        .path(path)
        .reason(reason)
        .error()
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
            .select_source(rift_history::GitSourceState::Index, None)
            .expect("selected index")
            .file(path)
            .expect("stage zero entry")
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
        let limits = WorkspaceIndexLimits::new(1, 16, 16, 8)?;
        let first = cache.git_source_bytes(&file(root, "first"), limits)?;
        let again = cache
            .clone()
            .git_source_bytes(&file(root, "first"), limits)?;
        assert!(Arc::ptr_eq(&first, &again));
        cache.clear_objects();
        assert_eq!(lock(&cache.object_bytes).bytes, 0);
        assert!(lock(&cache.object_bytes).entries.is_empty());
        assert_eq!(&**first, b"first");
        let second = cache.git_source_bytes(&file(root, "second"), limits)?;
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(&**first, b"first");
        let held = lock(&cache.object_bytes);
        assert_eq!(held.entries.len(), 1);
        assert_eq!(second.len(), 6);
        assert_eq!(held.bytes, second.capacity());
        drop(held);
        let lowered = WorkspaceIndexLimits::new(1, 4, 4, 8)?;
        assert!(
            cache
                .git_source_bytes(&file(root, "second"), lowered)
                .is_err()
        );
        assert!(lock(&cache.object_bytes).entries.is_empty());
        let uncached = WorkspaceIndexLimits::new(1, 16, 4, 8)?;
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
        let limits = WorkspaceIndexLimits::new(8, 4, 32, 8)?;
        let policy = WorkspaceSourcePolicy::build(
            root,
            limits,
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )?;
        std::fs::write(root.join("cafe\u{301}.txt"), b"raw\0")?;
        std::fs::write(root.join("large"), b"large")?;
        std::fs::write(root.join("empty"), b"")?;
        assert_eq!(policy.source_bytes("cafe\u{301}.txt")?.0, b"raw\0");
        assert_eq!(policy.source_bytes("empty")?.0, b"");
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
        assert_eq!(policy.source_bytes("file")?.0, b"source bytes");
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
        assert_eq!(policy.source_bytes("visible")?.0, b"visible bytes");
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
            let mut many = WorkspaceSourcePolicy::for_sources(root, limits, &visibility, &text)?;
            assert!(!many.visible(&root.join("src/kept.txt")));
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
                many.select_source(path)?;
                assert_eq!(
                    many.visible(&root.join(path)),
                    selected.visible(&root.join(path)),
                    "{path} after other paths"
                );
                assert!(!many.visible(&root.join("other/file.rs")));
            }
        }
        std::fs::write(root.join("other/.gitignore"), b"\xff\nhidden.rs\n")?;
        let full = WorkspaceSourcePolicy::build(root, limits, &SourceVisibility::default(), &text)?;
        assert!(full.visible(&root.join("other/file.rs")));
        assert!(!full.visible(&root.join("other/hidden.rs")));
        let selected = WorkspaceSourcePolicy::for_source(
            root,
            limits,
            &SourceVisibility::default(),
            &text,
            "src/kept.txt",
        )?;
        assert_eq!(selected.source_bytes("src/kept.txt")?.0, b"bytes");
        let mut many =
            WorkspaceSourcePolicy::for_sources(root, limits, &SourceVisibility::default(), &text)?;
        many.select_source("src/kept.txt")?;
        // The earlier selection must not have read or cached the other folder's rules.
        std::fs::write(root.join("other/.gitignore"), b"\xff\nfile.rs\n")?;
        many.select_source("other/file.rs")?;
        assert!(!many.visible(&root.join("other/file.rs")));
        assert!(many.source_bytes("src/kept.txt").is_err());
        for path in ["../escape", ".git/config"] {
            assert!(many.select_source(path).is_err(), "{path}");
            assert!(many.source_bytes("src/kept.txt").is_err(), "{path}");
        }
        many.select_source("src/kept.txt")?;
        assert_eq!(many.source_bytes("src/kept.txt")?.0, b"bytes");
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

#[cfg(test)]
mod contract_tests {
    use super::*;
    use rift_core::{SourceVisibility, TextFileInclusion};
    use rift_history::fixture::{commit_all, init};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// #2069: a composed path reads the listed entry only where both names reach it.
    #[test]
    fn saved_composed_names_require_one_resolved_entry() -> TestResult {
        for stored in ["caf\u{e9}", "cafe\u{301}"] {
            let directory = tempfile::tempdir()?;
            let root = directory.path().canonicalize()?;
            std::fs::create_dir(root.join(stored))?;
            std::fs::write(
                root.join(stored).join(format!("{stored}.rs")),
                "pub fn accent() {}",
            )?;
            let path = "caf\u{e9}/caf\u{e9}.rs";
            let policy = WorkspaceSourcePolicy::build(
                &root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )?;
            if root.join(path).exists() {
                assert_eq!(policy.source_bytes(path)?.0, b"pub fn accent() {}");
            } else {
                assert!(policy.source_bytes(path).is_err());
            }
            let upper = stored.to_uppercase();
            assert!(policy.source_bytes(&format!("{upper}/{upper}.rs")).is_err());
            #[cfg(unix)]
            {
                let link = "li\u{e9}n.rs";
                let target = format!("{stored}.rs");
                std::os::unix::fs::symlink(target, root.join(stored).join(link))?;
                assert!(policy.source_bytes(&format!("{stored}/{link}")).is_err());
            }
        }
        Ok(())
    }

    /// Exact names read their own bytes, including distinct Unicode forms and hard links.
    #[test]
    fn saved_exact_names_read_two_listed_entries() -> TestResult {
        use std::io::Write as _;
        for hard_link in [false, true] {
            let directory = tempfile::tempdir()?;
            let root = directory.path().canonicalize()?;
            let composed = root.join("caf\u{e9}.rs");
            let decomposed = root.join("cafe\u{301}.rs");
            std::fs::write(&composed, "pub fn first() {}")?;
            let created = if hard_link {
                std::fs::hard_link(&composed, &decomposed)
            } else {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&decomposed)
                    .and_then(|mut file| file.write_all(b"pub fn second() {}"))
            };
            let policy = WorkspaceSourcePolicy::build(
                &root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )?;
            match created {
                Ok(()) => {
                    assert_eq!(policy.source_bytes("caf\u{e9}.rs")?.0, b"pub fn first() {}");
                    let expected = if hard_link {
                        b"pub fn first() {}".as_slice()
                    } else {
                        b"pub fn second() {}".as_slice()
                    };
                    assert_eq!(policy.source_bytes("cafe\u{301}.rs")?.0, expected);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    assert_eq!(policy.source_bytes("caf\u{e9}.rs")?.0, b"pub fn first() {}");
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Neither source exclusions nor ignore rules can be bypassed with another Unicode form.
    #[test]
    fn saved_composed_names_keep_excluded_folders_hidden() -> TestResult {
        for stored in ["caf\u{e9}", "cafe\u{301}"] {
            for ignore in [false, true] {
                let directory = tempfile::tempdir()?;
                let root = directory.path().canonicalize()?;
                std::fs::create_dir(root.join(stored))?;
                std::fs::write(root.join(stored).join("file.rs"), "pub fn hidden() {}")?;
                let visibility = if ignore {
                    std::fs::write(root.join(".gitignore"), "caf\u{e9}/\n")?;
                    SourceVisibility::default()
                } else {
                    SourceVisibility::new(Vec::new(), vec!["caf\u{e9}/**".into()], true)
                };
                for one_source in [false, true] {
                    let policy = if one_source {
                        WorkspaceSourcePolicy::for_source(
                            &root,
                            WorkspaceIndexLimits::default(),
                            &visibility,
                            &TextFileInclusion::default(),
                            "caf\u{e9}/file.rs",
                        )?
                    } else {
                        WorkspaceSourcePolicy::build(
                            &root,
                            WorkspaceIndexLimits::default(),
                            &visibility,
                            &TextFileInclusion::default(),
                        )?
                    };
                    assert!(policy.source_bytes("caf\u{e9}/file.rs").is_err());
                }
            }
        }
        Ok(())
    }

    /// #2069: the index's composed rules also govern reads of decomposed stored names.
    #[cfg(target_os = "macos")]
    #[test]
    fn saved_composed_rules_read_decomposed_names() -> TestResult {
        let rules = [
            (
                SourceVisibility::new(vec!["caf\u{e9}/**".into()], Vec::new(), true),
                "",
            ),
            (
                SourceVisibility::default().with_force_include(vec!["caf\u{e9}/**".into()]),
                "*\n",
            ),
            (
                SourceVisibility::default(),
                "*\n!caf\u{e9}/\n!caf\u{e9}/file.rs\n",
            ),
        ];
        for (visibility, ignore) in rules {
            let directory = tempfile::tempdir()?;
            let root = directory.path().canonicalize()?;
            std::fs::create_dir(root.join("cafe\u{301}"))?;
            std::fs::write(root.join("cafe\u{301}/file.rs"), "pub fn accent() {}")?;
            std::fs::write(root.join(".gitignore"), ignore)?;
            for one_source in [false, true] {
                let policy = if one_source {
                    WorkspaceSourcePolicy::for_source(
                        &root,
                        WorkspaceIndexLimits::default(),
                        &visibility,
                        &TextFileInclusion::default(),
                        "caf\u{e9}/file.rs",
                    )?
                } else {
                    WorkspaceSourcePolicy::build(
                        &root,
                        WorkspaceIndexLimits::default(),
                        &visibility,
                        &TextFileInclusion::default(),
                    )?
                };
                assert_eq!(
                    policy.source_bytes("caf\u{e9}/file.rs")?.0,
                    b"pub fn accent() {}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn saved_exact_names_list_no_folder() -> TestResult {
        for name in ["plain/file.rs", "中文/文件.rs", "cafe\u{301}/file.rs"] {
            let directory = tempfile::tempdir()?;
            let root = directory.path().canonicalize()?;
            let absolute = root.join(name);
            std::fs::create_dir(absolute.parent().ok_or("parent folder")?)?;
            std::fs::write(&absolute, "pub fn exact() {}")?;
            let absolute = absolute.canonicalize()?;
            let path = absolute
                .strip_prefix(&root)?
                .to_str()
                .ok_or("Unicode path")?;
            let mut listings = 0;
            let stored = validate_source_name_with(&root, &absolute, path, |folder| {
                listings += 1;
                std::fs::read_dir(folder)
            })?;
            assert_eq!(stored, absolute);
            assert_eq!(listings, 0, "{name}");
        }
        Ok(())
    }

    #[test]
    fn saved_access_validates_canonical_names_at_opened_handles() -> TestResult {
        for step in [
            SourceReadStep::Validated,
            SourceReadStep::Opened,
            SourceReadStep::Read,
        ] {
            let directory = tempfile::tempdir()?;
            let root = directory.path().join("root");
            std::fs::create_dir(&root)?;
            std::fs::write(root.join("file"), "visible")?;
            let policy = WorkspaceSourcePolicy::for_source(
                &root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::new(vec!["file".into()], vec!["FILE".into()], true),
                &TextFileInclusion::default(),
                "file",
            )?;
            let mut read = false;
            let mut changed = false;
            let mut blocked = false;
            let result = policy.source_bytes_with("file", &|| false, |observed| {
                read |= observed == SourceReadStep::Read;
                if observed == step {
                    if let Err(error) = std::fs::rename(root.join("file"), root.join("FILE")) {
                        assert!(
                            cfg!(windows) && step != SourceReadStep::Validated,
                            "rename fixture: {error}"
                        );
                        changed = true;
                        blocked = true;
                        return;
                    }
                    std::fs::write(root.join("FILE"), "excluded").expect("replace contents");
                    changed = true;
                }
            });
            assert!(changed);
            if blocked {
                assert_eq!(result?.0, b"visible", "opened handles prevent the rename");
            } else {
                assert!(result.is_err(), "renamed file at {step:?}: {result:?}");
                assert_eq!(
                    read,
                    step == SourceReadStep::Read,
                    "refused before byte reads"
                );
            }
        }
        Ok(())
    }

    /// A root with one file, and the policy that reads it.
    fn one_file(text: &str) -> TestResult<(tempfile::TempDir, WorkspaceSourcePolicy)> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("root");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("file"), text)?;
        let policy = WorkspaceSourcePolicy::for_source(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            "file",
        )?;
        Ok((directory, policy))
    }

    #[test]
    fn a_file_saved_during_its_read_answers_with_the_new_text() -> TestResult {
        // An open file cannot be replaced on Windows.
        for replaced in [false, true].into_iter().take(1 + usize::from(cfg!(unix))) {
            for step in [
                SourceReadStep::Validated,
                SourceReadStep::Opened,
                SourceReadStep::Read,
            ] {
                let (directory, policy) = one_file("text")?;
                let file = directory.path().join("root/file");
                let mut saved = false;
                let mut pauses = WorkspaceSourcePolicy::READ_PAUSES_MAX;
                let (bytes, stat) = policy.settled_source_bytes_with(
                    "file",
                    &mut pauses,
                    &|| false,
                    |observed| {
                        if observed != step || std::mem::replace(&mut saved, true) {
                            return;
                        }
                        if replaced {
                            let beside = directory.path().join("beside");
                            std::fs::write(&beside, "the new text").expect("write beside");
                            std::fs::rename(&beside, &file).expect("replace the file");
                        } else {
                            std::fs::write(&file, "the new text").expect("write the file");
                        }
                    },
                )?;
                assert_eq!(bytes, b"the new text", "{step:?}, replaced {replaced}");
                assert_eq!(stat, FileStat::of(&std::fs::symlink_metadata(&file)?));
                assert_eq!(pauses, WorkspaceSourcePolicy::READ_PAUSES_MAX - 1);
            }
        }
        Ok(())
    }

    #[test]
    fn a_file_that_never_rests_is_refused_as_changing() -> TestResult {
        let (directory, policy) = one_file("")?;
        let file = directory.path().join("root/file");
        let mut pauses = WorkspaceSourcePolicy::READ_PAUSES_MAX;
        // The second read finds no pause left.
        for tries in [WorkspaceSourcePolicy::READ_PAUSES_MAX + 1, 1] {
            let mut saves = 0;
            let refused = policy
                .settled_source_bytes_with("file", &mut pauses, &|| false, |observed| {
                    if observed == SourceReadStep::Read {
                        saves += 1;
                        let length = std::fs::metadata(&file).expect("file length").len();
                        let longer = vec![b'x'; usize::try_from(length).expect("length") + 1];
                        std::fs::write(&file, longer).expect("write the file");
                    }
                })
                .expect_err("the file changes during every try");
            assert_eq!(refused.slug(), errors::server::read_source_changing::SLUG);
            assert_eq!((saves, pauses), (tries, 0));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_file_replaced_by_a_link_is_refused_in_every_try() -> TestResult {
        for linked_try in [1, 2] {
            for step in [
                SourceReadStep::Validated,
                SourceReadStep::Opened,
                SourceReadStep::Read,
            ] {
                let (directory, policy) = one_file("text")?;
                let file = directory.path().join("root/file");
                let outside = directory.path().join("outside");
                std::fs::write(&outside, "outside")?;
                let mut tries = 0;
                let mut pauses = WorkspaceSourcePolicy::READ_PAUSES_MAX;
                let refused = policy
                    .settled_source_bytes_with("file", &mut pauses, &|| false, |observed| {
                        tries += u32::from(observed == SourceReadStep::Validated);
                        if tries == linked_try && observed == step {
                            std::fs::remove_file(&file).expect("remove the file");
                            std::os::unix::fs::symlink(&outside, &file).expect("link");
                        } else if tries < linked_try && observed == SourceReadStep::Read {
                            std::fs::write(&file, "the new text").expect("write the file");
                        }
                    })
                    .expect_err("a link is never read");
                assert_ne!(refused.slug(), errors::server::read_source_changing::SLUG);
                assert_eq!(
                    tries, linked_try,
                    "refused at once at {step:?}: {refused:?}"
                );
                assert_eq!(
                    pauses,
                    WorkspaceSourcePolicy::READ_PAUSES_MAX + 1 - linked_try
                );
            }
        }
        Ok(())
    }

    #[test]
    fn saved_access_refuses_a_replaced_accepted_root() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("root");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("file"), "accepted bytes")?;
        let policy = WorkspaceSourcePolicy::for_source(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            "file",
        )?;
        std::fs::rename(&root, directory.path().join("previous"))?;
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("file"), "replacement bytes")?;
        assert!(policy.source_bytes("file").is_err());
        Ok(())
    }

    #[test]
    fn saved_access_validates_opened_root_name_and_identity_during_reads() -> TestResult {
        for replace in [false, true] {
            for step in [
                SourceReadStep::Validated,
                SourceReadStep::Opened,
                SourceReadStep::Read,
            ] {
                let directory = tempfile::tempdir()?;
                let root = directory.path().join("root");
                std::fs::create_dir(&root)?;
                std::fs::write(root.join("file"), "visible")?;
                let policy = WorkspaceSourcePolicy::for_source(
                    &root,
                    WorkspaceIndexLimits::default(),
                    &SourceVisibility::default(),
                    &TextFileInclusion::default(),
                    "file",
                )?;
                let mut blocked = false;
                let mut changed = false;
                let result = policy.source_bytes_with("file", &|| false, |observed| {
                    if observed != step {
                        return;
                    }
                    let moved = directory
                        .path()
                        .join(if replace { "previous" } else { "ROOT" });
                    if let Err(error) = std::fs::rename(&root, &moved) {
                        assert!(
                            cfg!(windows) && step != SourceReadStep::Validated,
                            "rename fixture: {error}"
                        );
                        blocked = true;
                    } else if replace {
                        std::fs::create_dir(&root).expect("replace root");
                        std::fs::write(root.join("file"), "other").expect("replacement bytes");
                    }
                    changed = true;
                });
                assert!(changed);
                if blocked {
                    assert_eq!(result?.0, b"visible", "opened parents prevent the rename");
                } else {
                    assert!(
                        result.is_err(),
                        "renamed root at {step:?}, replacement {replace}: {result:?}"
                    );
                }
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn saved_access_refuses_fifo_replacements_without_reading_bytes() -> TestResult {
        use nix::sys::stat::Mode;
        for (replace_root, step) in [
            (true, SourceReadStep::Validated),
            (false, SourceReadStep::Opened),
        ] {
            let directory = tempfile::tempdir()?;
            let root = directory.path().join("root");
            std::fs::create_dir(&root)?;
            std::fs::write(root.join("file"), "visible")?;
            let policy = WorkspaceSourcePolicy::for_source(
                &root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
                "file",
            )?;
            let mut changed = false;
            let mut read = false;
            let result = policy.source_bytes_with("file", &|| false, |observed| {
                read |= observed == SourceReadStep::Read;
                if observed == step {
                    let target = if replace_root {
                        root.clone()
                    } else {
                        root.join("file")
                    };
                    std::fs::rename(&target, directory.path().join("previous"))
                        .expect("rename fixture");
                    nix::unistd::mkfifo(&target, Mode::S_IRUSR | Mode::S_IWUSR)
                        .expect("FIFO fixture");
                    changed = true;
                }
            });
            assert!(changed);
            assert!(result.is_err());
            assert!(
                !read,
                "nonregular replacements are refused before byte reads"
            );
        }
        Ok(())
    }

    fn committed_file(root: &Path, path: &str) -> rift_history::GitSourceFile {
        let repository = rift_history::Repository::open(root).expect("repository");
        let revision = repository.resolve("HEAD").expect("commit");
        repository
            .select_source(rift_history::GitSourceState::Commit(revision), None)
            .expect("selected commit")
            .file(path)
            .expect("committed entry")
            .expect("committed file")
    }

    #[test]
    fn committed_wide_tree_charges_retained_capacity_and_reduced_bounds() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        for index in 0..512 {
            std::fs::write(
                root.join(format!("wide-{index:04}-{}", "x".repeat(80))),
                "wide",
            )?;
        }
        std::fs::write(root.join("first"), "first")?;
        std::fs::write(root.join("second"), "second")?;
        commit_all(root, "wide tree");
        let cache = WorkspaceContentCache::default();
        let broad = WorkspaceIndexLimits::new(8, 16, 2 * 1024 * 1024, 8)?;
        let first = cache.git_source_bytes(&committed_file(root, "first"), broad)?;
        assert_eq!(&**first, b"first");
        assert!(
            first.capacity() > 4096,
            "tree allocation reused: {}",
            first.capacity()
        );
        assert_eq!(lock(&cache.object_bytes).bytes, first.capacity());
        let again = cache.git_source_bytes(&committed_file(root, "first"), broad)?;
        assert!(Arc::ptr_eq(&first, &again));
        let one = WorkspaceIndexLimits::new(8, 16, first.capacity(), 8)?;
        let second = cache.git_source_bytes(&committed_file(root, "second"), one)?;
        assert_eq!(&**second, b"second");
        {
            let held = lock(&cache.object_bytes);
            assert_eq!(held.entries.len(), 1);
            assert_eq!(held.bytes, second.capacity());
            assert!(held.bytes <= one.workspace_bytes_max());
        }
        let lowered = WorkspaceIndexLimits::new(8, 16, second.capacity() - 1, 8)?;
        let uncached = cache.git_source_bytes(&committed_file(root, "second"), lowered)?;
        assert_eq!(&**uncached, b"second");
        assert!(lock(&cache.object_bytes).entries.is_empty());
        assert_eq!(lock(&cache.object_bytes).bytes, 0);
        assert_eq!(&**first, b"first");
        assert_eq!(&**second, b"second");
        Ok(())
    }
}
