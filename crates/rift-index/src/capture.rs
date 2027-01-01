//! Stat-keyed comparison of the workspace with one publication.
//!
//! Index validation captures the workspace on every request, and the capture is the
//! content comparison: a read accepts a publication only when every selected path still
//! holds the bytes the publication's record there names. A record whose stat the build
//! proved older than its read names those bytes while the stat stays put, so the capture
//! stats each path and reads only the paths whose stat moved or was never proven. A read
//! validates a changed path under its captured stat. Visible files without held records
//! use that same stat identity; file contents are never an identity fallback.

mod selection;
pub(crate) use selection::{DiscoveryInputs, MovedFolder, SelectionInputs};

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_core::{FileIdentity, FileKey, ProjectPath};

use crate::workspace::{ReadRecord, SelectionRules, WorkspaceIndexLimits, read_file_bytes};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use nix::sys::statfs::statfs;
pub(crate) use rift_core::FileStat;
use rift_core::FileState;
use rift_error::{RiftError, errors};
use same_file::Handle;

/// Root identity retained while metadata observations are reused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RootIdentity(Arc<Handle>);

impl RootIdentity {
    pub(crate) fn from_file(file: fs::File) -> std::io::Result<Self> {
        Handle::from_file(file).map(|handle| Self(Arc::new(handle)))
    }
}

/// Whether file metadata on the workspace filesystem records a status change time that
/// every write moves.
///
/// A rewrite can keep a file's length and restore its modification time; only a moved
/// status change time shows that rewrite. Without a verified status change time, an
/// unchanged stat proves nothing, so every capture reads every path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusChangeTime {
    /// The filesystem moves the status change time on every write.
    Verified,
    /// The platform records no status change time, or the filesystem type is not known
    /// to move it on every write.
    Unverified,
}

impl StatusChangeTime {
    /// The value for the filesystem holding `root`: verified for APFS and HFS+ on macOS
    /// and ext4 and tmpfs on Linux, unverified for Windows and every other filesystem type.
    pub(crate) fn of(root: &Path) -> Self {
        if filesystem_verifies_status_change_time(root) {
            Self::Verified
        } else {
            Self::Unverified
        }
    }
}

#[cfg(target_os = "linux")]
fn supports_stat_reuse_type(filesystem_type: nix::sys::statfs::FsType) -> bool {
    use nix::sys::statfs::{EXT4_SUPER_MAGIC, TMPFS_MAGIC};

    matches!(filesystem_type, EXT4_SUPER_MAGIC | TMPFS_MAGIC)
}

#[cfg(target_os = "macos")]
fn supports_stat_reuse_type(filesystem_type_name: &str) -> bool {
    matches!(filesystem_type_name, "apfs" | "hfs")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn filesystem_verifies_status_change_time(root: &Path) -> bool {
    statfs(root).is_ok_and(|filesystem| {
        #[cfg(target_os = "linux")]
        {
            supports_stat_reuse_type(filesystem.filesystem_type())
        }
        #[cfg(target_os = "macos")]
        {
            supports_stat_reuse_type(filesystem.filesystem_type_name())
        }
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn filesystem_verifies_status_change_time(_root: &Path) -> bool {
    false
}

/// Whether a capture of `root` on this platform can reuse recorded file keys, once a server
/// has claimed `root`: the claim makes `.rift`, so this makes it too.
#[cfg(test)]
pub(crate) fn supports_stat_reuse(root: &Path) -> bool {
    fs::create_dir_all(root.join(RIFT_STATE_DIRECTORY)).expect("state directory");
    CaptureBoundary::create(root, StatusChangeTime::of(root)).is_some()
}

/// The workspace filesystem's own time, taken before capture reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CaptureBoundary {
    modified: SystemTime,
    #[cfg(unix)]
    changed_seconds: i64,
    #[cfg(unix)]
    changed_nanoseconds: i64,
    #[cfg(unix)]
    device: u64,
}

impl CaptureBoundary {
    #[cfg(test)]
    pub(crate) fn create(root: &Path, status_change_time: StatusChangeTime) -> Option<Self> {
        Self::in_state(root, status_change_time, None)
    }

    /// Read the filesystem clock from the admitted state directory. A linked checkout
    /// uses only its external directory, even if a local `.rift` still exists. Captures
    /// create no files and read every path when the clock cannot be verified.
    pub(crate) fn in_state(
        root: &Path,
        status_change_time: StatusChangeTime,
        external: Option<&Path>,
    ) -> Option<Self> {
        if status_change_time == StatusChangeTime::Unverified {
            return None;
        }
        let root_metadata = fs::metadata(root).ok()?;
        if !root_metadata.is_dir() {
            return None;
        }
        if let Some(state) = external {
            return Self::from_folder(state, &root_metadata);
        }
        Self::from_folder(&root.join(RIFT_STATE_DIRECTORY), &root_metadata).or_else(|| {
            let repository = rift_history::Repository::open(root).ok()?;
            let shared = repository.common_directory().join(RIFT_STATE_DIRECTORY);
            Self::from_folder(&shared, &root_metadata)
        })
    }

    /// Sets the times of `folder` to the filesystem's present time and reads them back.
    /// `None` when `folder` is no folder of the filesystem that holds `root`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn from_folder(folder: &Path, root: &fs::Metadata) -> Option<Self> {
        use nix::fcntl::OFlag;
        use nix::sys::stat::futimens;
        use nix::sys::time::TimeSpec;
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

        let folder = fs::File::options()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).bits())
            .open(folder)
            .ok()?;
        if folder.metadata().ok()?.dev() != root.dev() {
            return None;
        }
        futimens(&folder, &TimeSpec::UTIME_NOW, &TimeSpec::UTIME_NOW).ok()?;
        let metadata = folder.metadata().ok()?;
        Some(Self {
            modified: metadata.modified().ok()?,
            changed_seconds: metadata.ctime(),
            changed_nanoseconds: metadata.ctime_nsec(),
            device: metadata.dev(),
        })
    }

    /// No other platform has a verified status change time.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn from_folder(_folder: &Path, _root: &fs::Metadata) -> Option<Self> {
        None
    }

    pub(crate) fn proves_old_file(self, stat: FileStat) -> bool {
        let old_modified = stat
            .modified
            .is_some_and(|modified| modified < self.modified);
        #[cfg(unix)]
        let old_status = stat.status.device == self.device
            && (stat.status.changed_seconds, stat.status.changed_nanoseconds)
                < (self.changed_seconds, self.changed_nanoseconds);
        // Without a status change time, metadata cannot prove a file old.
        #[cfg(not(unix))]
        let old_status = false;
        old_modified && old_status
    }

    pub(crate) fn is_not_before(self, previous: Self) -> bool {
        #[cfg(unix)]
        let status_follows = self.device == previous.device
            && (self.changed_seconds, self.changed_nanoseconds)
                >= (previous.changed_seconds, previous.changed_nanoseconds);
        #[cfg(not(unix))]
        let status_follows = false;
        self.modified >= previous.modified && status_follows
    }
}

pub(crate) fn root_identity(root: &Path) -> Option<RootIdentity> {
    Handle::from_path(root)
        .ok()
        .map(|handle| RootIdentity(Arc::new(handle)))
}

/// Each path's stat and verdict from the last request-time capture, so the next capture
/// reads only the paths whose stat moved.
///
/// A verdict says what the bytes at one stat were compared against: the publication's
/// record at that path, named by its identity key, or no record. The next capture reuses
/// a verdict only when the stat matches, the publication still holds the same record, and
/// both the modification time and the status change time precede the filesystem boundary
/// that validated the bytes. Reuse retains that original boundary, preventing reuse within
/// the same timestamp tick. Only filesystem types with a verified status change time reuse
/// verdicts; Windows and every other type read every unproven file again.
///
/// A record holds the paths of one capture alone, so it stays within `files_max`, and it
/// is reused only under the limits, root identity, and filesystem boundary it was captured
/// with. A failed boundary, changed root, or backwards timestamp makes the next capture
/// read every unproven file again.
#[derive(Default)]
pub struct LastCapture {
    limits: Option<WorkspaceIndexLimits>,
    paths: HashMap<PathBuf, RecordedPath>,
    pub(crate) selection: Option<Arc<CaptureSelection>>,
    read: usize,
    boundary: Option<CaptureBoundary>,
    root_identity: Option<RootIdentity>,
    /// The status change time every capture from this record uses; `None` reads it from
    /// the workspace filesystem.
    status_change_time: Option<StatusChangeTime>,
}

/// One path's metadata and its validated project-relative spelling, when indexed.
struct RecordedPath {
    capture: CapturedPath,
    project: Option<Arc<ProjectPath>>,
}

/// Paths selected under one canonical root, including files the byte capture refused.
#[derive(Clone, Debug)]
pub(crate) struct CaptureSelection {
    pub(crate) root: PathBuf,
    pub(crate) source: Vec<PathBuf>,
    pub(crate) other: Vec<PathBuf>,
    pub(crate) inputs: Option<Arc<SelectionInputs>>,
    /// What the discovery selected by, for a folder that is listed again.
    pub(crate) rules: Option<Arc<SelectionRules>>,
    pub(crate) boundary: Option<CaptureBoundary>,
}

impl LastCapture {
    /// An empty record for one capture of up to `paths` paths under `limits`, keeping the
    /// status change time `last` captured with.
    pub(crate) fn under(
        limits: WorkspaceIndexLimits,
        paths: usize,
        boundary: Option<CaptureBoundary>,
        root_identity: Option<RootIdentity>,
        last: &Self,
    ) -> Self {
        Self {
            limits: Some(limits),
            paths: HashMap::with_capacity(paths),
            selection: None,
            read: 0,
            boundary,
            root_identity,
            status_change_time: last.status_change_time,
        }
    }

    /// An empty record whose captures use `status_change_time` instead of the value the
    /// workspace filesystem reports.
    #[cfg(test)]
    pub(crate) fn with_status_change_time(status_change_time: StatusChangeTime) -> Self {
        Self {
            status_change_time: Some(status_change_time),
            ..Self::default()
        }
    }

    /// The status change time captures of `root` from this record use.
    pub(crate) fn status_change_time_at(&self, root: &Path) -> StatusChangeTime {
        self.status_change_time
            .unwrap_or_else(|| StatusChangeTime::of(root))
    }

    /// The boundary for the next capture of `root` from this record.
    #[cfg(test)]
    pub(crate) fn boundary_at(&self, root: &Path) -> Option<CaptureBoundary> {
        CaptureBoundary::create(root, self.status_change_time_at(root))
    }

    /// The boundary that validated the paths held by this capture.
    pub(crate) const fn recorded_boundary(&self) -> Option<CaptureBoundary> {
        self.boundary
    }

    pub(crate) fn selection_for(
        &self,
        limits: WorkspaceIndexLimits,
    ) -> Option<&Arc<CaptureSelection>> {
        (self.limits == Some(limits))
            .then_some(self.selection.as_ref())
            .flatten()
    }

    /// How many selected paths the capture read. Other selected paths kept their
    /// recorded verdict or the publication's proven record.
    #[must_use]
    pub fn read_paths(&self) -> usize {
        self.read
    }

    /// Whether the next capture may keep this record's verdicts for paths whose stat did
    /// not move: false when this record's capture had no filesystem boundary, such as on a
    /// filesystem without a verified status change time.
    #[must_use]
    pub const fn reuses_unchanged_paths(&self) -> bool {
        self.boundary.is_some()
    }

    /// The recorded capture of `path` when `stat` matches it under the same limits and the
    /// publication still holds the record it was compared against.
    fn reusable(
        &self,
        path: &Path,
        stat: FileStat,
        held: Option<&FileState>,
        limits: WorkspaceIndexLimits,
        (boundary, root_identity): (Option<CaptureBoundary>, Option<&RootIdentity>),
    ) -> Option<CapturedPath> {
        let (Some(previous_boundary), Some(boundary)) = (self.boundary, boundary) else {
            return None;
        };
        if self.limits != Some(limits)
            || stat.modified.is_none()
            || self.root_identity.as_ref() != root_identity
            || self.root_identity.is_none()
            || !boundary.is_not_before(previous_boundary)
        {
            return None;
        }
        self.paths
            .get(path)
            .map(|recorded| &recorded.capture)
            .filter(|captured| {
                captured.stat == stat
                    && captured.compared().as_ref() == held
                    && captured
                        .boundary
                        .is_some_and(|proof| proof.proves_old_file(stat))
            })
            .cloned()
    }

    pub(crate) fn captured(&self, path: &Path) -> Option<CapturedPath> {
        self.paths
            .get(path)
            .map(|recorded| recorded.capture.clone())
    }

    pub(crate) fn project_path(&self, root: &Path, path: &Path) -> Option<&Arc<ProjectPath>> {
        self.selection
            .as_ref()
            .filter(|selection| selection.root == root)?;
        self.paths.get(path)?.project.as_ref()
    }

    pub(crate) fn root_identity(&self) -> Option<RootIdentity> {
        self.root_identity.clone()
    }

    pub(crate) fn record_projected(
        &mut self,
        path: &Path,
        captured: CapturedPath,
        was_read: bool,
        project: Option<Arc<ProjectPath>>,
    ) {
        self.paths.insert(
            path.to_path_buf(),
            RecordedPath {
                capture: captured,
                project,
            },
        );
        self.read += usize::from(was_read);
    }
}

impl std::fmt::Debug for LastCapture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LastCapture")
            .field("paths", &self.paths.len())
            .field("read", &self.read)
            .finish_non_exhaustive()
    }
}

/// What a publication holds at one path, as a capture compares the file against it.
#[derive(Clone, Debug)]
pub(crate) struct HeldRecord<'a> {
    /// The identity, stat and proof observed when the build read from disk.
    pub(crate) read: Option<&'a ReadRecord>,
    /// The record's identity key with its executable bit, what observations compare.
    pub(crate) state: FileState,
    /// Source bytes already held by the publication.
    pub(crate) bytes: &'a [u8],
}

impl HeldRecord<'_> {
    /// Whether the path still holds the stat recorded by the publication.
    pub(crate) fn holds(&self, stat: FileStat) -> bool {
        self.read.is_some_and(|read| read.stat == stat)
            && self.state.executable() == stat.executable()
    }

    /// The key of other bytes the file at `path` holds under `stat`, the stat of this
    /// record. A record keyed by a Git blob leaves that key to the bytes of the blob.
    pub(crate) fn rewritten_key(&self, path: &Path, stat: FileStat) -> FileKey {
        let held = self.state.key();
        match held.capture_identity() {
            Some(FileIdentity::Stat(_)) => held.rewritten(),
            _ => FileKey::captured(path, FileIdentity::Stat(stat)),
        }
    }
}

/// How one capture may use the records a publication proved.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CaptureProof<'a> {
    pub(crate) boundary: Option<CaptureBoundary>,
    pub(crate) root_identity: Option<&'a RootIdentity>,
    /// Whether the publication's own proven records hold for this capture: the build's
    /// boundary precedes this capture's and the root is the one the build read.
    pub(crate) trusts_records: bool,
}

/// Captures `path` against `held`, the publication's record there: the record itself when
/// its proven stat still matches, the verdict `last` recorded when its stat did not move,
/// otherwise a fresh read validated under its stat. The flag says whether
/// the path was read.
pub(crate) fn capture_path(
    path: &Path,
    limits: WorkspaceIndexLimits,
    held: Option<HeldRecord<'_>>,
    last: &LastCapture,
    proof: CaptureProof<'_>,
) -> Result<(CapturedPath, bool), RiftError> {
    capture_path_with(path, limits, held, last, proof, || {})
}

fn capture_path_with(
    path: &Path,
    limits: WorkspaceIndexLimits,
    held: Option<HeldRecord<'_>>,
    last: &LastCapture,
    proof: CaptureProof<'_>,
    before_open: impl FnOnce(),
) -> Result<(CapturedPath, bool), RiftError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| capture_io_error(path, error))?;
    if !metadata.is_file() {
        return errors::index::workspace_changed_during_capture()
            .path(path)
            .fail();
    }
    let stat = FileStat::of(&metadata);
    if let Some(record) = &held
        && proof.trusts_records
        && record
            .read
            .is_some_and(|read| read.proven && read.stat == stat)
    {
        return Ok((
            CapturedPath {
                stat,
                verdict: Verdict::Held,
                length: usize::try_from(stat.length).unwrap_or(usize::MAX),
                compared: Some(record.state.clone()),
                boundary: None,
            },
            false,
        ));
    }
    let compared = held.as_ref().map(|record| record.state.clone());
    // A file that keeps its key under a later read differed from the read before it by its
    // stat alone, so the earlier verdict tells nothing of a record that holds this stat.
    let holds_stat = held.as_ref().is_some_and(|record| record.holds(stat));
    if let Some(captured) = last
        .reusable(
            path,
            stat,
            compared.as_ref(),
            limits,
            (proof.boundary, proof.root_identity),
        )
        .filter(|captured| !holds_stat || captured.verdict() != Verdict::Differs)
    {
        return Ok((captured, false));
    }
    before_open();
    match CapturedFile::read(path, limits, held, proof) {
        Err(error) if read_denied(&error) => Ok((
            CapturedPath {
                stat,
                verdict: Verdict::LeftOut,
                length: 0,
                compared,
                boundary: None,
            },
            true,
        )),
        Err(error) => {
            let Some((_, after)) = rewritten_path(&error) else {
                return Err(error);
            };
            Ok((
                CapturedPath {
                    stat: after,
                    verdict: Verdict::Rewritten,
                    length: 0,
                    compared,
                    boundary: None,
                },
                true,
            ))
        }
        Ok(captured) => Ok((captured, true)),
    }
}

/// What one capture found at a path, compared with the publication's record there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The file holds the identity, bytes and executable bit the publication names.
    Held,
    /// The file reads as one the index leaves out: past `file_bytes_max`, holding a NUL
    /// byte, not UTF-8, or closed to this process.
    LeftOut,
    /// The file has another identity or bytes, or the publication holds no record there.
    Differs,
    /// The file changed during the read. No bytes or reusable proof survived.
    Rewritten,
}

/// One path's stat and what capturing it found.
#[derive(Clone, Debug)]
pub(crate) struct CapturedPath {
    stat: FileStat,
    verdict: Verdict,
    /// The bytes the file counts against `workspace_bytes_max` when the index reads it.
    length: usize,
    compared: Option<FileState>,
    boundary: Option<CaptureBoundary>,
}

impl CapturedPath {
    /// The stat the capture observed.
    pub(crate) const fn stat(&self) -> FileStat {
        self.stat
    }

    /// What the capture found.
    pub(crate) const fn verdict(&self) -> Verdict {
        self.verdict
    }

    /// The bytes the file counts against `workspace_bytes_max`, `None` for a file the
    /// index leaves out.
    pub(crate) const fn indexed_length(&self) -> Option<usize> {
        match self.verdict {
            Verdict::Held | Verdict::Differs => Some(self.length),
            Verdict::LeftOut | Verdict::Rewritten => None,
        }
    }

    /// The publication record's identity key the bytes were compared against.
    pub(crate) fn compared(&self) -> Option<FileState> {
        self.compared.clone()
    }
}

/// One file read by a capture.
pub(crate) struct CapturedFile;

impl CapturedFile {
    /// Reads the file under its open handle's stat and compares with the held bytes.
    /// The file is left out when the index leaves it out: past
    /// `file_bytes_max`, holding a NUL byte, or invalid in its declared encoding.
    fn read(
        path: &Path,
        limits: WorkspaceIndexLimits,
        held: Option<HeldRecord<'_>>,
        proof: CaptureProof<'_>,
    ) -> Result<CapturedPath, RiftError> {
        let (bytes, stat) = Self::read_bytes(path, limits, || after_capture_read(path))?;
        let within_bound = bytes.len() <= limits.file_bytes_max();
        let verdict = if !within_bound || bytes.contains(&0) {
            Verdict::LeftOut
        } else {
            match rift_core::source_text::decode(path, &bytes) {
                Err(_) => Verdict::LeftOut,
                Ok(text)
                    if held.as_ref().is_some_and(|record| {
                        record.holds(stat) && record.bytes == text.as_bytes()
                    }) =>
                {
                    Verdict::Held
                }
                Ok(_) => Verdict::Differs,
            }
        };
        let compared = held.map(|record| record.state);
        Ok(CapturedPath {
            stat,
            verdict,
            length: bytes.len(),
            compared,
            boundary: proof
                .boundary
                .filter(|boundary| boundary.proves_old_file(stat)),
        })
    }

    /// Reads `path`, then runs `after_read` before checking that path still names the open file.
    pub(crate) fn read_bytes(
        path: &Path,
        limits: WorkspaceIndexLimits,
        after_read: impl FnOnce(),
    ) -> Result<(Vec<u8>, FileStat), RiftError> {
        let handle = open_capture_file(path)?;
        let metadata = handle
            .metadata()
            .map_err(|error| capture_io_error(path, error))?;
        if !metadata.is_file() {
            return errors::index::workspace_changed_during_capture()
                .path(path)
                .fail();
        }
        let stat = FileStat::of(&metadata);
        let bytes = read_file_bytes(&handle, path, limits)?;
        after_read();
        if let Some(after) = rewritten_during_read(path, &handle, stat)? {
            return errors::index::workspace_changed_during_capture()
                .path(path)
                .source(RewrittenWhileRead {
                    path: path.to_path_buf(),
                    after,
                })
                .fail();
        }
        Ok((bytes, stat))
    }
}

/// Check the name as well as the open file. On Windows the stat alone
/// cannot distinguish two files of equal length and modification time.
pub(crate) fn rewritten_during_read(
    path: &Path,
    handle: &fs::File,
    stat: FileStat,
) -> Result<Option<FileStat>, RiftError> {
    let after_path = fs::symlink_metadata(path).map_err(|error| capture_io_error(path, error))?;
    if !after_path.is_file() {
        return errors::index::workspace_changed_during_capture()
            .path(path)
            .fail();
    }
    let after = FileStat::of(&after_path);
    #[cfg(not(unix))]
    let replaced = {
        let identity = handle
            .try_clone()
            .and_then(Handle::from_file)
            .map_err(|error| capture_io_error(path, error))?;
        identity != Handle::from_path(path).map_err(|error| capture_io_error(path, error))?
    };
    #[cfg(unix)]
    let replaced = {
        let _ = handle;
        false // FileStat includes the device and inode.
    };
    Ok((replaced || after != stat).then_some(after))
}

/// The read a test hook waits for.
#[cfg(any(test, feature = "fixtures"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ReadSeam {
    /// The read that takes a file's bytes into an index.
    Catalog,
    /// The read that compares a file with the bytes a publication holds.
    Capture,
}

/// What a test runs once under one read.
#[cfg(any(test, feature = "fixtures"))]
pub type ReadHook = Box<dyn FnOnce() + Send>;

/// Hooks tests installed, by the read and the canonical path each one waits for.
#[cfg(any(test, feature = "fixtures"))]
static READ_HOOKS: std::sync::Mutex<std::collections::BTreeMap<(ReadSeam, PathBuf), ReadHook>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(any(test, feature = "fixtures"))]
fn on_read(seam: ReadSeam, path: &Path, hook: ReadHook) {
    let path = fs::canonicalize(path).expect("a hooked path exists");
    READ_HOOKS
        .lock()
        .expect("read hooks")
        .insert((seam, path), hook);
}

#[cfg(any(test, feature = "fixtures"))]
fn after_read(seam: ReadSeam, path: &Path) {
    let hook = READ_HOOKS
        .lock()
        .expect("read hooks")
        .remove(&(seam, path.to_path_buf()));
    if let Some(hook) = hook {
        hook();
    }
}

/// Runs `hook` once, after the next capture has read the bytes of `path` and before it
/// checks that the path still names what it read. A test uses it to move a file under one
/// capture read without a second thread.
///
/// # Panics
///
/// Panics when `path` cannot be canonicalized or the hook registry is poisoned.
#[cfg(any(test, feature = "fixtures"))]
pub fn on_capture_read(path: &Path, hook: ReadHook) {
    on_read(ReadSeam::Capture, path, hook);
}

/// Runs `hook` once, after the next index read has taken the bytes of `path`, or was denied
/// them: a startup or rebuild read, before it records the file's stat after the read.
///
/// # Panics
///
/// Panics when `path` cannot be canonicalized or the hook registry is poisoned.
#[cfg(any(test, feature = "fixtures"))]
pub fn on_catalog_read(path: &Path, hook: ReadHook) {
    on_read(ReadSeam::Catalog, path, hook);
}

/// Runs and drops the hook a test installed for the capture read of `path`, if any.
#[cfg(any(test, feature = "fixtures"))]
fn after_capture_read(path: &Path) {
    after_read(ReadSeam::Capture, path);
}

#[cfg(not(any(test, feature = "fixtures")))]
#[inline]
const fn after_capture_read(_path: &Path) {}

/// Runs and drops the hook a test installed for the index read of `path`, if any.
#[cfg(any(test, feature = "fixtures"))]
pub(crate) fn after_catalog_read(path: &Path) {
    after_read(ReadSeam::Catalog, path);
}

#[cfg(not(any(test, feature = "fixtures")))]
#[inline]
pub(crate) const fn after_catalog_read(_path: &Path) {}

/// Why one capture read refused: the path named a regular file before and after the read,
/// and the file's stat moved in between. The read raises it as the source of
/// `rift.index.workspace_changed_during_capture`. A removed path, a removed parent, and a
/// path that names anything but a regular file refuse without it.
#[derive(Debug)]
struct RewrittenWhileRead {
    path: PathBuf,
    after: FileStat,
}

impl std::fmt::Display for RewrittenWhileRead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} was rewritten while it was read",
            self.path.display()
        )
    }
}

impl std::error::Error for RewrittenWhileRead {}

/// The file `error` names as rewritten while it was read, when that is why a capture
/// refused.
fn rewritten_path(error: &RiftError) -> Option<(&Path, FileStat)> {
    use std::error::Error as _;

    error
        .source()
        .and_then(|source| source.downcast_ref::<RewrittenWhileRead>())
        .map(|rewritten| (rewritten.path.as_path(), rewritten.after))
}

/// Opens a capture path without following a symbolic link or waiting on a pipe that
/// replaced a regular file. The caller checks the opened handle's file type.
pub(crate) fn open_capture_file(path: &Path) -> Result<fs::File, RiftError> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        use nix::fcntl::OFlag;

        options.custom_flags((OFlag::O_NONBLOCK | OFlag::O_NOFOLLOW).bits());
    }
    options.open(path).map_err(|error| {
        if fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
            return errors::index::workspace_changed_during_capture()
                .path(path)
                .source(error)
                .error();
        }
        capture_io_error(path, error)
    })
}

/// The folders between a root and the paths of one batch, each read from the disk once.
///
/// A whole walk descends no folder that is a link, so a path below one lies outside the
/// workspace, whatever the link's target holds. The root itself is never checked: a
/// workspace may be opened through a link.
pub(crate) struct WalkedFolders<'root> {
    root: &'root Path,
    linked: HashMap<PathBuf, bool>,
}

impl<'root> WalkedFolders<'root> {
    pub(crate) fn below(root: &'root Path) -> Self {
        Self {
            root,
            linked: HashMap::new(),
        }
    }

    /// Whether a folder between the root and `path` is a link. Work is one metadata read
    /// per folder no earlier path of the batch lies below.
    pub(crate) fn link_above(&mut self, path: &Path) -> bool {
        let mut unread = Vec::new();
        let mut linked = false;
        for folder in path.ancestors().skip(1) {
            if folder == self.root || !folder.starts_with(self.root) {
                break;
            }
            if let Some(known) = self.linked.get(folder) {
                linked = *known;
                break;
            }
            unread.push(folder);
        }
        for folder in unread.into_iter().rev() {
            linked = linked
                || fs::symlink_metadata(folder)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink());
            self.linked.insert(folder.to_path_buf(), linked);
        }
        linked
    }
}

/// Rechecks failed entries without following a symlink whose target may be absent.
/// A delete-pending entry can refuse metadata while its removed parent reports `NotFound`.
pub(crate) fn path_was_removed(path: &Path) -> bool {
    let missing = |path: &Path| {
        fs::symlink_metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    };
    missing(path) || path.parent().is_some_and(missing)
}

/// Preserves an I/O failure, requesting recapture when the entry was removed.
pub(crate) fn capture_io_error(path: &Path, source: std::io::Error) -> RiftError {
    if source.kind() == std::io::ErrorKind::NotFound || path_was_removed(path) {
        errors::index::workspace_changed_during_capture()
            .path(path)
            .source(source)
            .error()
    } else {
        errors::index::workspace_filesystem()
            .path(path)
            .source(source)
            .error()
    }
}

/// Whether `error` reports an entry still on disk that this process has no permission to
/// read. Such an entry is left out of the index, and every other file is read.
pub(crate) fn read_denied(error: &RiftError) -> bool {
    use std::error::Error as _;

    error.slug() == errors::index::workspace_filesystem::SLUG
        && error
            .source()
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .is_some_and(|source| source.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Whether the folder of `path` lets this process look at no entry in it, so the metadata
/// of `path` is closed as well.
pub(crate) fn in_closed_folder(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
        && !path_was_removed(path)
}

/// Whether `path` is a folder this process has no permission to list.
#[must_use]
pub fn closed_folder(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
        && fs::read_dir(path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Whether `path`, a file or a folder, is closed to this process as it is on disk now.
pub(crate) fn closed_on_disk(path: &Path) -> bool {
    in_closed_folder(path)
        || closed_folder(path)
        || open_capture_file(path).is_err_and(|error| read_denied(&error))
}

/// Rechecks a denied path once the parallel capture has closed its file handles.
#[cfg(any(windows, test))]
pub(crate) fn recheck_denied_capture(path: &Path, error: RiftError) -> RiftError {
    if read_denied(&error) && path_was_removed(path) {
        return errors::index::workspace_changed_during_capture()
            .path(path)
            .source(error)
            .error();
    }
    error
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{LastCapture, capture_path_with};
    use crate::workspace::WorkspaceIndexLimits;
    use rift_error::errors;

    #[cfg(target_os = "linux")]
    #[test]
    fn test_stat_reuse_filesystem_allowlist_is_closed() {
        use nix::sys::statfs::{EXT4_SUPER_MAGIC, OVERLAYFS_SUPER_MAGIC, TMPFS_MAGIC};

        assert!(super::supports_stat_reuse_type(EXT4_SUPER_MAGIC));
        assert!(super::supports_stat_reuse_type(TMPFS_MAGIC));
        assert!(!super::supports_stat_reuse_type(OVERLAYFS_SUPER_MAGIC));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_stat_reuse_filesystem_allowlist_is_closed() {
        for supported in ["apfs", "hfs"] {
            assert!(super::supports_stat_reuse_type(supported));
        }
        for unsupported in ["msdos", "exfat", "nfs", "unknown"] {
            assert!(!super::supports_stat_reuse_type(unsupported));
        }
    }

    #[test]
    fn test_capture_refuses_path_replaced_after_read() {
        use std::fs::OpenOptions;

        use super::CapturedFile;

        let directory = tempfile::tempdir().expect("workspace");
        let path = directory.path().join("source.rs");
        let replacement = directory.path().join("replacement.rs");
        let modified = std::time::SystemTime::now();
        fs::write(&path, b"pub fn old() {}\n").expect("original source");
        fs::write(&replacement, b"pub fn new() {}\n").expect("replacement source");
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("original handle")
            .set_modified(modified)
            .expect("set original time");
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&replacement)
            .expect("replacement handle")
            .set_modified(modified)
            .expect("set replacement time");
        let original_metadata = fs::metadata(&path).expect("original stat");
        let replacement_metadata = fs::metadata(&replacement).expect("replacement stat");
        assert_eq!(original_metadata.len(), replacement_metadata.len());
        assert_eq!(
            original_metadata.modified().expect("original mtime"),
            replacement_metadata.modified().expect("replacement mtime")
        );

        let result = CapturedFile::read_bytes(&path, WorkspaceIndexLimits::default(), || {
            fs::remove_file(&path).expect("remove captured path");
            fs::rename(&replacement, &path).expect("install replacement at captured path");
        });
        let Err(error) = result else {
            panic!("path identity change invalidates capture");
        };

        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
    }

    #[test]
    fn steady_regular_replacements_are_rewrites() {
        let directory = tempfile::tempdir().expect("workspace");
        let path = directory.path().join("generated.rs");
        fs::write(&path, "pub fn a() {}").expect("source");
        for name in ["b", "c"] {
            let next = directory.path().join("next");
            fs::write(&next, format!("pub fn {name}() {{}}")).expect("replacement");
            let error =
                super::CapturedFile::read_bytes(&path, WorkspaceIndexLimits::default(), || {
                    fs::rename(&path, directory.path().join(name))
                        .expect("move the open regular file");
                    fs::rename(&next, &path).expect("replace the regular file");
                })
                .expect_err("the bytes belonged to the old file");
            assert_eq!(
                super::rewritten_path(&error).map(|(path, _)| path),
                Some(path.as_path())
            );
        }
    }

    #[test]
    fn a_file_rewritten_under_the_read_is_named_as_rewritten() {
        use super::CapturedFile;

        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("moving.rs");
        fs::write(&path, "pub fn moving() {}\n").expect("source");

        let error = CapturedFile::read_bytes(&path, WorkspaceIndexLimits::default(), || {
            fs::write(&path, "pub fn moving() {}\npub fn moved() {}\n").expect("rewrite");
        })
        .expect_err("a rewrite under the read refuses the capture");

        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        assert_eq!(
            super::rewritten_path(&error),
            Some((
                path.as_path(),
                rift_core::FileStat::of(&fs::metadata(&path).expect("new stat"))
            ))
        );
    }

    #[test]
    fn a_path_that_stops_naming_a_file_under_the_read_is_not_a_rewrite() {
        use super::CapturedFile;

        let directory = tempfile::tempdir().expect("temporary directory");
        let removed = directory.path().join("removed.rs");
        let replaced = directory.path().join("replaced.rs");
        let orphaned = directory.path().join("gone").join("orphaned.rs");
        fs::create_dir(directory.path().join("gone")).expect("parent");
        for path in [&removed, &replaced, &orphaned] {
            fs::write(path, "pub fn held() {}\n").expect("source");
        }
        let limits = WorkspaceIndexLimits::default();
        let refusals = [
            CapturedFile::read_bytes(&removed, limits, || {
                fs::remove_file(&removed).expect("remove file");
            }),
            CapturedFile::read_bytes(&replaced, limits, || {
                fs::remove_file(&replaced).expect("remove file");
                fs::create_dir(&replaced).expect("directory at the path");
            }),
            CapturedFile::read_bytes(&orphaned, limits, || {
                fs::remove_dir_all(directory.path().join("gone")).expect("remove parent");
            }),
        ];
        for refusal in refusals {
            let error = refusal.expect_err("the path no longer names the file");
            assert_eq!(
                error.slug(),
                errors::index::workspace_changed_during_capture::SLUG
            );
            assert_eq!(super::rewritten_path(&error), None);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_capture_open_uses_nonblocking_mode() {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};

        let file = tempfile::NamedTempFile::new().expect("file");
        let opened = super::open_capture_file(file.path()).expect("open regular file");
        let flags =
            OFlag::from_bits_truncate(fcntl(&opened, FcntlArg::F_GETFL).expect("open flags"));
        assert!(flags.contains(OFlag::O_NONBLOCK));
    }

    /// Delete-pending files can report access errors before metadata reports removal (#785).
    #[test]
    fn test_capture_classifies_a_permission_error_for_a_removed_path_as_changed() {
        let directory = tempfile::tempdir().expect("workspace");
        let path = directory.path().join("source.rs");
        fs::write(&path, b"pub fn source() {}\n").expect("source file");
        let source = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        fs::remove_file(&path).expect("remove after the failure, before checking metadata");
        let error = super::capture_io_error(&path, source);
        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        let source = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .expect("original capture error");
        assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn test_capture_refuses_a_permission_error_for_an_existing_path() {
        let directory = tempfile::tempdir().expect("workspace");
        let path = directory.path().join("source.rs");
        fs::write(&path, b"pub fn source() {}\n").expect("source file");
        let source = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let error = super::capture_io_error(&path, source);
        assert_eq!(error.slug(), errors::index::workspace_filesystem::SLUG);
        let source = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .expect("original capture error");
        assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn test_denied_capture_retries_only_after_the_path_disappears() {
        use std::error::Error as _;
        use std::io::{Error, ErrorKind};

        let directory = tempfile::tempdir().expect("workspace");
        let removed = directory.path().join("b");
        let nested = removed.join("nested");
        let path = nested.join("gone.rs");
        fs::create_dir_all(nested).expect("nested directory");
        fs::write(&path, b"pub fn source() {}\n").expect("source file");
        let denied = super::capture_io_error(&path, Error::from(ErrorKind::PermissionDenied));
        let present = super::recheck_denied_capture(&path, denied.clone());
        assert_eq!(present.slug(), errors::index::workspace_filesystem::SLUG);
        assert_eq!(present.to_string(), denied.to_string());
        assert_eq!(
            present
                .source()
                .and_then(|source| source.downcast_ref::<Error>())
                .expect("original denial")
                .kind(),
            ErrorKind::PermissionDenied
        );

        fs::remove_dir_all(removed).expect("remove directory before the capture joins");
        let changed = super::recheck_denied_capture(&path, denied);
        assert_eq!(
            changed.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
    }

    #[test]
    fn test_capture_classifies_a_read_error_after_removal_as_changed() {
        struct RemovedDuringRead(std::path::PathBuf);

        impl std::io::Read for RemovedDuringRead {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                fs::remove_file(&self.0).expect("remove before returning a read error");
                Err(std::io::Error::other("read failed during removal"))
            }
        }

        let directory = tempfile::tempdir().expect("workspace");
        let path = directory.path().join("source.rs");
        fs::write(&path, b"pub fn source() {}\n").expect("source file");
        let reader = RemovedDuringRead(path.clone());
        let limits = WorkspaceIndexLimits::default();
        let error = crate::workspace::read_file_bytes(reader, &path, limits)
            .expect_err("removed entry requests recapture");
        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        assert_eq!(
            std::error::Error::source(&error)
                .expect("original read error")
                .to_string(),
            "read failed during removal"
        );
    }

    #[test]
    fn test_capture_classifies_a_missing_open_path_as_changed() {
        let directory = tempfile::tempdir().expect("workspace");
        let path = directory.path().join("source.rs");
        fs::write(&path, b"pub fn source() {}\n").expect("source file");
        let result = capture_path_with(
            &path,
            WorkspaceIndexLimits::default(),
            None,
            &LastCapture::default(),
            super::CaptureProof {
                boundary: None,
                root_identity: None,
                trusts_records: false,
            },
            || fs::remove_file(&path).expect("remove after stat, before open"),
        );
        let Err(error) = result else {
            panic!("removed path fails the capture");
        };
        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        assert!(
            std::error::Error::source(&error).is_some(),
            "missing path keeps original operating-system cause"
        );
    }
}
