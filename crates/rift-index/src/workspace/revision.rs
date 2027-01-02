//! The tree revision one publication answers for, and the reads that key its files.
//!
//! A revision is `<origin>.<serial>`: the origin names the store the publications come
//! from and the serial moves on each publication that changes a file. Neither is derived
//! from file bytes, so naming a publication costs nothing per file.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_core::{FileIdentity, FileStat, ProjectPath};
use rift_error::{RiftError, errors};
use rift_history::{GitIndexSnapshot, GitIndexSource};

use super::{ReadRecord, TextSourceFile, WorkspaceIndex, metadata_is_executable};
use crate::capture::{
    CaptureBoundary, RootIdentity, SelectionInputs, StatusChangeTime, root_identity,
};

/// The file below the state directory that records a store's revision origin.
const ORIGIN_FILE: &str = "tree-origin";

/// The file below the state directory that records the serial no lineage of the store
/// has reached yet.
const SERIAL_FILE: &str = "tree-serial";

/// How many serials one write of [`SERIAL_FILE`] reserves, so a publication writes the
/// file once in this many.
const SERIAL_RESERVE: u64 = 1 << 16;

/// How far ahead of the clock a recorded serial may be, in microseconds: 366 days. A
/// clock that moved back by less keeps its serials above the recorded one. A value
/// further ahead was not written by a lineage of this store, so it is read as absent and
/// the next publication records a new one. The bound also keeps every serial far below
/// the largest `u64`.
const SERIAL_AHEAD_MAX: u64 = 366 * 24 * 60 * 60 * 1_000_000;

/// The tree revision one publication answers for: `<origin>.<serial>`, the origin as 16
/// lowercase hex characters and the serial in decimal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorkspaceRevision {
    origin: u64,
    serial: u64,
}

impl WorkspaceRevision {
    /// A concurrent publisher can supply the revision a full rewrite actually kept.
    pub(super) fn stored(value: &str) -> Option<Self> {
        let (origin, serial) = value.split_once('.')?;
        Some(Self {
            origin: u64::from_str_radix(origin, 16).ok()?,
            serial: serial.parse().ok()?,
        })
    }

    /// The serial this revision carries.
    #[must_use]
    pub const fn serial(&self) -> u64 {
        self.serial
    }

    /// The earliest revision a publication that changes a file after this one answers
    /// for: the next serial under the same origin.
    #[must_use]
    pub const fn successor(self) -> Self {
        Self {
            origin: self.origin,
            serial: self.serial.saturating_add(1),
        }
    }
}

impl std::fmt::Display for WorkspaceRevision {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:016x}.{}", self.origin, self.serial)
    }
}

/// The revisions one store hands out: one origin, and one serial counter every build
/// from that store takes its next serial from.
///
/// A lineage hands out serials from a block it reserved in the store's record, which
/// names a serial ahead of every block. A lineage starts at the later of its start time
/// in microseconds and that record, so no restart hands out a serial an earlier process
/// handed out, also after the clock moved back. Within one process no two lineages of
/// the store reserve the same block; across processes nothing locks the record, and one
/// server per workspace keeps a second writer away. A build that is superseded before
/// publication never shares its serial with another build.
#[derive(Debug)]
pub(crate) struct RevisionLineage {
    origin: u64,
    serials: Mutex<Serials>,
    _lease: Option<Arc<std::fs::File>>,
}

/// Where one lineage is in its serials.
#[derive(Debug)]
struct Serials {
    /// The serial handed out last, or the one before the first.
    last: u64,
    /// The end of the block this lineage reserved: a serial at or past it needs a new
    /// block.
    limit: u64,
    /// The state directory that records the store's serial. A detached lineage has none
    /// and reserves nothing.
    directory: Option<PathBuf>,
}

/// Held while one lineage reads and replaces a store's record, so two lineages of one
/// process never reserve the same block.
static RECORD: Mutex<()> = Mutex::new(());

impl RevisionLineage {
    /// The lineage of the store under `root`: the origin `.rift/tree-origin` records, or a
    /// new random origin, recorded there when the state directory exists.
    #[cfg(test)]
    pub(crate) fn open(root: &Path) -> Arc<Self> {
        Self::open_in(root.join(RIFT_STATE_DIRECTORY), None)
    }

    fn open_in(directory: PathBuf, lease: Option<Arc<std::fs::File>>) -> Arc<Self> {
        let path = directory.join(ORIGIN_FILE);
        let origin = fs::read_to_string(&path)
            .ok()
            .and_then(|recorded| u64::from_str_radix(recorded.trim(), 16).ok())
            .unwrap_or_else(|| {
                let origin = random_u64();
                if directory.is_dir() {
                    let _ = record_origin(&directory, &path, origin);
                }
                origin
            });
        let now = now_micros();
        let start = now.max(recorded_serial(&directory, now));
        Arc::new(Self {
            origin,
            _lease: lease,
            serials: Mutex::new(Serials {
                last: start,
                // The first serial reaches this limit, so the first publication reserves
                // a block of its own, also over a record this lineage refused.
                limit: start,
                directory: directory.is_dir().then_some(directory),
            }),
        })
    }

    /// A lineage no store records, for an index built from Git objects or a test.
    pub(crate) fn detached() -> Arc<Self> {
        let start = now_micros();
        Arc::new(Self {
            origin: random_u64(),
            _lease: None,
            serials: Mutex::new(Serials {
                last: start,
                limit: start,
                directory: None,
            }),
        })
    }

    /// The next revision this lineage hands out.
    ///
    /// # Errors
    /// Returns `workspace_revision_exhausted` when the serial cannot advance, and a
    /// filesystem error when the store cannot record the block the serial is in. Neither
    /// hands out a serial, so no revision repeats.
    pub(crate) fn next(&self) -> Result<WorkspaceRevision, RiftError> {
        let mut serials = self.serials.lock().unwrap_or_else(PoisonError::into_inner);
        let directory = serials.directory.clone();
        let exhausted = || exhausted(directory.as_deref());
        let mut serial = serials.last.checked_add(1).ok_or_else(exhausted)?;
        if serial >= serials.limit
            && let Some(directory) = directory.as_deref()
        {
            let (first, limit) = reserve_block(directory, serial)
                .map_err(|error| error.unwrap_or_else(exhausted))?;
            serial = first;
            serials.limit = limit;
        }
        serials.last = serial;
        Ok(WorkspaceRevision {
            origin: self.origin,
            serial,
        })
    }
}

/// The refusal of a serial that cannot advance, naming the record of the store when it
/// has one.
fn exhausted(directory: Option<&Path>) -> RiftError {
    let error = errors::index::workspace_revision_exhausted();
    match directory {
        Some(directory) => error.path(directory.join(SERIAL_FILE)).error(),
        None => error.error(),
    }
}

/// The serial the store under `directory` records as ahead of every block, or zero when
/// it records none or one too far ahead of `now` to be a lineage's.
fn recorded_serial(directory: &Path, now: u64) -> u64 {
    fs::read_to_string(directory.join(SERIAL_FILE))
        .ok()
        .and_then(|recorded| recorded.trim().parse::<u64>().ok())
        .filter(|&recorded| recorded <= now.saturating_add(SERIAL_AHEAD_MAX))
        .unwrap_or(0)
}

/// Reserves the block that starts at the later of `serial` and the store's record, and
/// moves the record to the block's end. The record therefore never moves back: a lineage
/// that fell behind another one's block starts its next block after it.
///
/// Returns the block's first serial and its end. `Err(None)` means no block is left
/// below the largest serial, and `Err(Some(_))` that the record could not be written.
fn reserve_block(directory: &Path, serial: u64) -> Result<(u64, u64), Option<RiftError>> {
    let _record = RECORD.lock().unwrap_or_else(PoisonError::into_inner);
    let first = serial.max(recorded_serial(directory, now_micros()));
    let limit = first.checked_add(SERIAL_RESERVE).ok_or(None)?;
    record_serial(directory, limit).map_err(|error| {
        Some(
            errors::index::workspace_filesystem()
                .path(directory.join(SERIAL_FILE))
                .source(error)
                .error(),
        )
    })?;
    Ok((first, limit))
}

/// Replaces the recorded serial through a synced temporary file, so a power loss leaves
/// the earlier value or this one, never a partial file.
fn record_serial(directory: &Path, serial: u64) -> std::io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    writeln!(file, "{serial}")?;
    file.as_file().sync_all()?;
    file.persist(directory.join(SERIAL_FILE))
        .map_err(|error| error.error)?;
    Ok(())
}

fn record_origin(directory: &Path, path: &Path, origin: u64) -> std::io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    writeln!(file, "{origin:016x}")?;
    file.persist_noclobber(path).map_err(|error| error.error)?;
    Ok(())
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
        })
}

/// A value no other call in this or an earlier process returns: the process id, the
/// clock, and a counter, mixed so neighboring calls differ in every bit.
fn random_u64() -> u64 {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let calls = CALLS.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let mixed = (u64::from(std::process::id()) << 32)
        ^ u64::try_from(nanos & u128::from(u64::MAX)).unwrap_or(0)
        ^ calls.rotate_left(17);
    splitmix(mixed)
}

/// Finalizes one 64-bit value so every input bit moves every output bit.
const fn splitmix(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// What a capture needs to trust the records one publication holds: the boundary its
/// newest build created before reading, and the root those reads named.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReadProof {
    pub(crate) boundary: Option<CaptureBoundary>,
    pub(crate) root_identity: Option<RootIdentity>,
    /// Keep the original discovery time even when a later edit extends the index.
    pub(crate) discovery: Option<Arc<(CaptureBoundary, Arc<SelectionInputs>)>>,
}

impl ReadProof {
    pub(crate) fn with_inputs(mut self, inputs: Option<&Arc<SelectionInputs>>) -> Self {
        self.discovery = self.boundary.zip(inputs.cloned()).map(Arc::new);
        self
    }

    /// Whether a capture under `boundary` of the root `root_identity` names may trust the
    /// records these reads proved.
    pub(crate) fn trusted_by(
        &self,
        boundary: Option<CaptureBoundary>,
        root_identity: Option<&RootIdentity>,
    ) -> bool {
        match (self.boundary, boundary) {
            (Some(read), Some(capture)) => {
                capture.is_not_before(read)
                    && self.root_identity.is_some()
                    && self.root_identity.as_ref() == root_identity
            }
            _ => false,
        }
    }

    /// The proof that holds after a build that read under `next` extends records read
    /// under `self`: the newer boundary when time moved forward and the root stayed,
    /// otherwise none, so no capture trusts records read before the move.
    pub(crate) fn extended(&self, next: Self) -> Self {
        let follows = match (self.boundary, next.boundary) {
            (Some(previous), Some(boundary)) => boundary.is_not_before(previous),
            _ => false,
        };
        if follows && self.root_identity == next.root_identity {
            Self {
                discovery: self.discovery.clone(),
                ..next
            }
        } else {
            Self::default()
        }
    }
}

/// What every build of one workspace index shares: the revision lineage, and the
/// repository whose Git index names the files it reads.
#[derive(Clone, Debug)]
pub(crate) struct IndexLineage {
    external_state: Option<Arc<Path>>,
    revisions: Arc<RevisionLineage>,
    git: Option<Arc<GitIndexSource>>,
}

impl IndexLineage {
    /// Standalone builds have no server election to supply the checkout's state.
    pub(crate) fn state(root: &Path) -> Result<PathBuf, RiftError> {
        let local = root.join(RIFT_STATE_DIRECTORY);
        let Some(repo) = rift_history::Repository::discover_for_storage(root)? else {
            return Ok(local);
        };
        Ok(crate::repository_generation::Location::new(&repo)?
            .linked_state(repo.root())
            .unwrap_or(local))
    }

    /// The revision records can live outside the checkout Git removes.
    pub(crate) fn open_in(root: &Path, state: Option<PathBuf>) -> Result<Self, RiftError> {
        let state = match state {
            Some(elected) => elected,
            None => Self::state(root)?,
        };
        let lease = crate::repository_generation::lease_linked_store(&state, state.is_dir())
            .map_err(|error| {
                errors::index::workspace_filesystem()
                    .path(&state)
                    .source(error)
                    .error()
            })?;
        Ok(Self {
            external_state: (state != root.join(RIFT_STATE_DIRECTORY))
                .then(|| Arc::from(state.as_path())),
            revisions: RevisionLineage::open_in(state, lease),
            git: GitIndexSource::open(root).map(Arc::new),
        })
    }

    /// A lineage no store records and no repository backs.
    pub(crate) fn detached() -> Self {
        Self {
            external_state: None,
            revisions: RevisionLineage::detached(),
            git: None,
        }
    }

    /// The next revision this lineage hands out.
    ///
    /// # Errors
    /// Returns the refusal of [`RevisionLineage::next`].
    pub(crate) fn next(&self) -> Result<WorkspaceRevision, RiftError> {
        self.revisions.next()
    }

    /// The context for one build's reads below `root`.
    pub(crate) fn read(&self, root: &Path) -> BuildRead {
        BuildRead::at(
            root,
            self.git.as_deref(),
            self.boundary(root, StatusChangeTime::of(root)),
        )
    }

    pub(crate) fn boundary(&self, root: &Path, time: StatusChangeTime) -> Option<CaptureBoundary> {
        CaptureBoundary::in_state(root, time, self.external_state.as_deref())
    }
}

/// The context of one build's reads: the boundary it created before reading, and the Git
/// index its files take blob identities from.
#[derive(Clone, Debug, Default)]
pub(crate) struct BuildRead {
    proof: ReadProof,
    git: Option<GitIndexSnapshot>,
    base: Option<BaseRead>,
    /// The index whose files these reads share where the texts are equal.
    texts: Option<Arc<WorkspaceIndex>>,
    ahead: Option<Arc<ReadAhead>>,
}

/// The bytes the workers of one parallel batch may still read before the in-order fold
/// counts them.
#[derive(Debug)]
struct ReadAhead {
    left: AtomicUsize,
}

/// The bytes of one file taken from a [`ReadAhead`]. They are given back when the file is
/// left out, and stay taken once [`Self::keep`] says the batch holds the file.
#[derive(Debug)]
pub(crate) struct ReadBytes<'batch> {
    ahead: Option<&'batch ReadAhead>,
    length: usize,
}

impl ReadBytes<'_> {
    /// Leaves the bytes taken: the batch holds the file until its fold.
    pub(crate) fn keep(mut self) {
        self.ahead = None;
    }
}

impl Drop for ReadBytes<'_> {
    fn drop(&mut self) {
        if let Some(ahead) = self.ahead {
            ahead.left.fetch_add(self.length, Ordering::Relaxed);
        }
    }
}

/// Why a worker read no byte of a file: the files of its batch read so far leave no room
/// for it. The fold reads the file in its turn.
#[derive(Debug)]
struct PastReadAhead;

impl std::fmt::Display for PastReadAhead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the files read beside it leave no room for the file")
    }
}

impl std::error::Error for PastReadAhead {}

/// What a worker read of one file, or what `again` reads in the file's turn when the worker
/// left it for lack of room.
pub(crate) fn read_in_turn<File>(
    read: Result<File, RiftError>,
    again: impl FnOnce() -> Result<File, RiftError>,
) -> Result<File, RiftError> {
    use std::error::Error as _;

    match read {
        Err(error)
            if error
                .source()
                .is_some_and(|source| source.downcast_ref::<PastReadAhead>().is_some()) =>
        {
            again()
        }
        read => read,
    }
}

/// The index of the main checkout a build lays its tree over, and how many files this
/// build's reads took from it.
#[derive(Clone, Debug)]
struct BaseRead {
    index: Arc<WorkspaceIndex>,
    taken: Arc<AtomicUsize>,
}

impl BuildRead {
    /// The context for one build of `root`: a fresh boundary, and the Git index `git`
    /// last wrote.
    fn at(root: &Path, git: Option<&GitIndexSource>, boundary: Option<CaptureBoundary>) -> Self {
        Self {
            proof: ReadProof {
                boundary,
                root_identity: root_identity(root),
                discovery: None,
            },
            git: git.and_then(GitIndexSource::snapshot),
            base: None,
            texts: None,
            ahead: None,
        }
    }

    /// These reads for the workers of one batch, which hold at most `bytes` before its fold
    /// counts them.
    pub(crate) fn ahead(&self, bytes: usize) -> Self {
        Self {
            ahead: Some(Arc::new(ReadAhead {
                left: AtomicUsize::new(bytes),
            })),
            ..self.clone()
        }
    }

    /// Takes the `length` bytes of the file at `path` from the room of the batch.
    ///
    /// # Errors
    /// Refuses a file the batch has no room for, which [`read_in_turn`] reads later.
    pub(crate) fn take_bytes(&self, path: &Path, length: u64) -> Result<ReadBytes<'_>, RiftError> {
        let length = usize::try_from(length).unwrap_or(usize::MAX);
        let ahead = self.ahead.as_deref();
        if let Some(ahead) = ahead
            && ahead
                .left
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                    left.checked_sub(length)
                })
                .is_err()
        {
            return errors::index::workspace_changed_during_capture()
                .path(path)
                .source(PastReadAhead)
                .fail();
        }
        Ok(ReadBytes { ahead, length })
    }

    /// These reads, taking from `base` every file Git proves holds the blob `base` holds
    /// at the same path, and sharing every other file whose text equals the one there.
    pub(crate) fn beside(mut self, base: Option<Arc<WorkspaceIndex>>) -> Self {
        self.texts.clone_from(&base);
        self.base = base.map(|index| BaseRead {
            index,
            taken: Arc::default(),
        });
        self
    }

    /// These reads, sharing every file whose text equals the one `base` holds at the same
    /// path. It adds no file taken by its stat: the bytes read decide.
    pub(crate) fn sharing(&self, base: &Arc<WorkspaceIndex>) -> Self {
        Self {
            texts: Some(Arc::clone(base)),
            ..self.clone()
        }
    }

    /// How many files these reads took from the base without reading their bytes.
    pub(crate) fn taken_from_base(&self) -> usize {
        self.base
            .as_ref()
            .map_or(0, |base| base.taken.load(Ordering::Relaxed))
    }

    /// The file at `path`, with the content the base holds there, when the open `file`
    /// holds the same blob: its stat proves its Git index entry as [`Self::stat_blob`]
    /// reads it, and the base holds that blob, with the same executable bit, at the same
    /// path. No byte of the file is read. Every other file answers nothing and is read.
    pub(crate) fn take_from_base(
        &self,
        (path, stored): (&ProjectPath, &str),
        file: &fs::File,
        metadata: &fs::Metadata,
        held: Option<FileStat>,
    ) -> Option<TextSourceFile> {
        let base = self.base.as_ref()?;
        let identity = self.stat_blob(stored, file, FileStat::of(metadata), held)?;
        let executable = metadata_is_executable(metadata);
        let content = base.index.held_content(
            path,
            &rift_core::FileKey::captured(std::path::Path::new(path.as_str()), identity),
            executable,
        )?;
        base.taken.fetch_add(1, Ordering::Relaxed);
        Some(TextSourceFile::holding(
            path.clone(),
            content,
            rift_core::FileKey::captured(std::path::Path::new(path.as_str()), identity),
            executable,
            ReadRecord {
                identity,
                stat: FileStat::of(metadata),
                proven: true,
            },
        ))
    }

    /// `file` as the base holds it, when both hold the same text and executable bit: the
    /// base's text and key under this read, so that the tree shares the file and derives
    /// nothing from it. This covers the files [`Self::take_from_base`] can't prove equal,
    /// such as those of a worktree whose index names only whole seconds. The text was read
    /// already, and only texts of one length are compared.
    pub(crate) fn share_with_base(&self, file: TextSourceFile) -> TextSourceFile {
        let Some(base) = &self.texts else {
            return file;
        };
        match base.held_text(file.path()) {
            Some(held)
                if held.path().stored_name() == file.path().stored_name()
                    && held.executable() == file.executable()
                    && !Arc::ptr_eq(held.shared_content(), file.shared_content())
                    && held.shared_content() == file.shared_content() =>
            {
                held.reread(file.read_record(), file.executable())
            }
            _ => file,
        }
    }

    /// The blob the Git index entry at `path` stages, when the stat of the open `file`
    /// equals the entry's under Git's racy rule and `stat` has not moved from `held`, the
    /// stat the publication proved there. A same-length rewrite that restores the
    /// modification time leaves Git's entry matching while the full stat moved, so the
    /// stat Rift proved outranks the entry's.
    fn stat_blob(
        &self,
        path: &str,
        file: &fs::File,
        stat: FileStat,
        held: Option<FileStat>,
    ) -> Option<FileIdentity> {
        if held.is_some_and(|held| held != stat) {
            return None;
        }
        self.git.as_ref()?.blob(path, file)
    }

    /// The proof these reads give a capture.
    pub(crate) fn proof(&self) -> ReadProof {
        self.proof.clone()
    }

    /// What reading `path` through `file` observed: `before` is the stat the
    /// open handle reported before the read and `after` the one it reported after.
    ///
    /// A file whose stat moved during the read has no identity its bytes are known to
    /// match, so it keeps an unproven stat identity and the next capture reads it again.
    /// A tracked file holds the blob its Git index entry stages only when its stat proves
    /// it. Every other file is keyed by the stat captured from its open handle.
    pub(crate) fn record(
        &self,
        path: &str,
        file: &fs::File,
        before: FileStat,
        after: FileStat,
        held: Option<FileStat>,
    ) -> ReadRecord {
        if before != after {
            return ReadRecord::unproven(before);
        }
        let stat_proven = self
            .proof
            .boundary
            .is_some_and(|boundary| boundary.proves_old_file(before));
        if let Some(identity) = self.stat_blob(path, file, before, held) {
            return ReadRecord {
                identity,
                stat: before,
                proven: true,
            };
        }
        ReadRecord {
            identity: FileIdentity::Stat(before),
            stat: before,
            proven: stat_proven,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RevisionLineage;

    #[test]
    fn a_lineage_hands_out_increasing_serials_under_one_origin() {
        let lineage = RevisionLineage::detached();
        let first = lineage.next().expect("serial");
        let second = lineage.next().expect("serial");
        assert_eq!(first.origin, second.origin);
        assert!(second.serial > first.serial);
        let rendered = first.to_string();
        let (origin, serial) = rendered.split_once('.').expect("origin and serial");
        assert_eq!(origin.len(), 16);
        assert_eq!(serial.parse::<u64>().ok(), Some(first.serial));
    }

    #[test]
    fn a_store_keeps_its_origin_across_lineages() {
        let directory = tempfile::tempdir().expect("workspace");
        std::fs::create_dir(directory.path().join(".rift")).expect("state directory");
        let first = RevisionLineage::open(directory.path())
            .next()
            .expect("serial");
        let second = RevisionLineage::open(directory.path())
            .next()
            .expect("serial");
        assert_eq!(first.origin, second.origin, "the origin is persisted");
        assert_ne!(first, second, "a restart never repeats a revision");
    }

    #[test]
    fn a_store_never_repeats_a_serial_after_the_clock_moved_back() {
        let directory = tempfile::tempdir().expect("workspace");
        let state = directory.path().join(".rift");
        std::fs::create_dir(&state).expect("state directory");
        let first = RevisionLineage::open(directory.path())
            .next()
            .expect("serial");
        let recorded = |state: &std::path::Path| {
            std::fs::read_to_string(state.join(super::SERIAL_FILE))
                .expect("recorded serial")
                .trim()
                .parse::<u64>()
                .expect("decimal serial")
        };
        assert!(recorded(&state) > first.serial);

        // An earlier process ran while the clock was a day ahead of this one.
        let ahead = first.serial + 86_400_000_000;
        std::fs::write(state.join(super::SERIAL_FILE), format!("{ahead}\n"))
            .expect("serial ahead of the clock");
        let lineage = RevisionLineage::open(directory.path());
        let second = lineage.next().expect("serial");
        assert_eq!(second.origin, first.origin);
        assert!(second.serial > ahead);
        assert!(recorded(&state) > second.serial);
        assert!(lineage.next().expect("serial").serial > second.serial);

        // A value no lineage of this store wrote is read as absent and recorded over.
        for refused in [
            u64::MAX,
            u64::MAX - 5,
            first.serial + 2 * super::SERIAL_AHEAD_MAX,
        ] {
            std::fs::write(state.join(super::SERIAL_FILE), format!("{refused}\n"))
                .expect("implausible serial");
            let third = RevisionLineage::open(directory.path())
                .next()
                .expect("serial");
            assert!(third.serial > first.serial);
            assert!(third.serial < ahead);
            assert!(recorded(&state) > third.serial);
            assert!(recorded(&state) < refused);
        }
    }

    #[test]
    fn a_serial_that_cannot_advance_is_refused_and_never_wraps() {
        use std::sync::Mutex;

        use super::Serials;

        let slug = rift_error::errors::index::workspace_revision_exhausted::SLUG;
        let at_the_end = RevisionLineage {
            origin: 1,
            _lease: None,
            serials: Mutex::new(Serials {
                last: u64::MAX,
                limit: u64::MAX,
                directory: None,
            }),
        };
        assert_eq!(at_the_end.next().expect_err("no serial left").slug(), slug);
        assert_eq!(at_the_end.next().expect_err("still none").slug(), slug);

        // A store cannot record a serial above one this close to the end.
        let directory = tempfile::tempdir().expect("workspace");
        let near_the_end = RevisionLineage {
            origin: 1,
            _lease: None,
            serials: Mutex::new(Serials {
                last: u64::MAX - 8,
                limit: 0,
                directory: Some(directory.path().to_owned()),
            }),
        };
        assert_eq!(
            near_the_end.next().expect_err("no reserve left").slug(),
            slug
        );
        assert!(!directory.path().join(super::SERIAL_FILE).exists());
    }

    #[test]
    fn a_store_that_cannot_record_a_serial_hands_out_none() {
        use std::sync::Mutex;

        use super::Serials;

        let directory = tempfile::tempdir().expect("workspace");
        let missing = directory.path().join("absent");
        let lineage = RevisionLineage {
            origin: 1,
            _lease: None,
            serials: Mutex::new(Serials {
                last: 7,
                limit: 7,
                directory: Some(missing.clone()),
            }),
        };
        for _ in 0..2 {
            assert_eq!(
                lineage.next().expect_err("unrecorded serial").slug(),
                rift_error::errors::index::workspace_filesystem::SLUG
            );
        }
        // Once the record can be written, the lineage hands out the serial the refused
        // calls kept.
        std::fs::create_dir(&missing).expect("state directory");
        assert_eq!(lineage.next().expect("serial").serial, 8);
        assert_eq!(lineage.next().expect("serial").serial, 9);
    }

    #[test]
    fn two_lineages_of_one_store_share_no_serial_and_never_lower_the_record() {
        let directory = tempfile::tempdir().expect("workspace");
        let state = directory.path().join(".rift");
        std::fs::create_dir(&state).expect("state directory");
        let recorded = || {
            std::fs::read_to_string(state.join(super::SERIAL_FILE))
                .expect("recorded serial")
                .trim()
                .parse::<u64>()
                .expect("decimal serial")
        };
        let slow = RevisionLineage::open(directory.path());
        let first = slow.next().expect("serial");
        let fast = RevisionLineage::open(directory.path());
        let mut seen = std::collections::BTreeSet::from([first.serial]);
        // The second lineage takes a block past the first one's, and then a later one.
        for _ in 0..=super::SERIAL_RESERVE {
            assert!(seen.insert(fast.next().expect("serial").serial));
        }
        let ahead = recorded();
        assert!(seen.iter().all(|&serial| serial < ahead));
        // The first lineage uses up its block and reserves the next one after both.
        for _ in 0..=super::SERIAL_RESERVE {
            assert!(seen.insert(slow.next().expect("serial").serial));
            assert!(recorded() >= ahead);
        }
        assert!(recorded() > ahead);
        assert!(seen.iter().all(|&serial| serial < recorded()));
    }
}
