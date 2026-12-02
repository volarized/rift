//! The tree revision one publication answers for, and the reads that key its files.
//!
//! A revision is `<origin>.<serial>`: the origin names the store the publications come
//! from and the serial moves on each publication that changes a file. Neither is derived
//! from file bytes, so naming a publication costs nothing per file.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_core::{FileIdentity, FileStat, ProjectPath};
use rift_error::{RiftError, errors};
use rift_history::{GitIndexSnapshot, GitIndexSource};

use super::ReadRecord;
use crate::capture::{CaptureBoundary, RootIdentity, StatusChangeTime, root_identity};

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

    /// The revision's bytes, as derived identity material absorbs them.
    pub(crate) fn to_bytes(self) -> [u8; 16] {
        let mut bytes = [0_u8; 16];
        bytes[..8].copy_from_slice(&self.origin.to_be_bytes());
        bytes[8..].copy_from_slice(&self.serial.to_be_bytes());
        bytes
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
/// The counter starts at the later of the lineage's start time in microseconds and the
/// serial the store recorded as not reached, so a restart that reads the same persisted
/// origin never hands out a serial an earlier process handed out, also after the clock
/// moved back. A build that is superseded before publication never shares its serial with
/// another build.
#[derive(Debug)]
pub(crate) struct RevisionLineage {
    origin: u64,
    serial: AtomicU64,
    /// The recorded serial no lineage has reached, and where it is recorded. A detached
    /// lineage records none.
    reserved: Mutex<(u64, Option<PathBuf>)>,
}

impl RevisionLineage {
    /// The lineage of the store under `root`: the origin `.rift/tree-origin` records, or a
    /// new random origin, recorded there when the state directory exists.
    pub(crate) fn open(root: &Path) -> Arc<Self> {
        let directory = root.join(RIFT_STATE_DIRECTORY);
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
        let recorded = fs::read_to_string(directory.join(SERIAL_FILE))
            .ok()
            .and_then(|recorded| recorded.trim().parse::<u64>().ok())
            .filter(|&recorded| recorded <= now.saturating_add(SERIAL_AHEAD_MAX))
            .unwrap_or(0);
        let start = now.max(recorded);
        Arc::new(Self {
            origin,
            serial: AtomicU64::new(start),
            // The first serial reaches this limit, so the first publication records a
            // serial of its own, also over a value this lineage refused.
            reserved: Mutex::new((start, directory.is_dir().then_some(directory))),
        })
    }

    /// A lineage no store records, for an index built from Git objects or a test.
    pub(crate) fn detached() -> Arc<Self> {
        let start = now_micros();
        Arc::new(Self {
            origin: random_u64(),
            serial: AtomicU64::new(start),
            reserved: Mutex::new((start, None)),
        })
    }

    /// The next revision this lineage hands out.
    ///
    /// # Errors
    /// Returns `workspace_revision_exhausted` when the serial cannot advance, and a
    /// filesystem error when the store cannot record a serial above this one. Neither
    /// hands out a serial, so no revision repeats.
    pub(crate) fn next(&self) -> Result<WorkspaceRevision, RiftError> {
        let previous = self
            .serial
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |serial| {
                serial.checked_add(1)
            })
            .map_err(|_| self.exhausted())?;
        let serial = previous + 1;
        self.reserve(serial)?;
        Ok(WorkspaceRevision {
            origin: self.origin,
            serial,
        })
    }

    /// Records a serial above `serial` once `serial` reaches the recorded one, so the
    /// store always names a serial no lineage has handed out.
    fn reserve(&self, serial: u64) -> Result<(), RiftError> {
        let mut reserved = self.reserved.lock().unwrap_or_else(PoisonError::into_inner);
        let (limit, directory) = &mut *reserved;
        if serial < *limit {
            return Ok(());
        }
        let Some(directory) = directory.as_deref() else {
            return Ok(());
        };
        let next = serial
            .checked_add(SERIAL_RESERVE)
            .ok_or_else(|| exhausted(Some(directory)))?;
        record_serial(directory, next).map_err(|error| {
            errors::index::workspace_filesystem()
                .path(directory.join(SERIAL_FILE))
                .source(error)
                .error()
        })?;
        *limit = next;
        Ok(())
    }

    fn exhausted(&self) -> RiftError {
        let reserved = self.reserved.lock().unwrap_or_else(PoisonError::into_inner);
        exhausted(reserved.1.as_deref())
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
}

impl ReadProof {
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
            next
        } else {
            Self::default()
        }
    }
}

/// What every build of one workspace index shares: the revision lineage, and the
/// repository whose Git index names the files it reads.
#[derive(Clone, Debug)]
pub(crate) struct IndexLineage {
    revisions: Arc<RevisionLineage>,
    git: Option<Arc<GitIndexSource>>,
}

impl IndexLineage {
    /// The lineage of the store under `root`, with the repository that versions it.
    pub(crate) fn open(root: &Path) -> Self {
        Self {
            revisions: RevisionLineage::open(root),
            git: GitIndexSource::open(root).map(Arc::new),
        }
    }

    /// A lineage no store records and no repository backs.
    pub(crate) fn detached() -> Self {
        Self {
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
        BuildRead::at(root, self.git.as_deref())
    }
}

/// The context of one build's reads: the boundary it created before reading, and the Git
/// index its files take blob identities from.
#[derive(Clone, Debug, Default)]
pub(crate) struct BuildRead {
    proof: ReadProof,
    git: Option<GitIndexSnapshot>,
}

impl BuildRead {
    /// The context for one build of `root`: a fresh boundary, and the Git index `git`
    /// last wrote.
    pub(crate) fn at(root: &Path, git: Option<&GitIndexSource>) -> Self {
        Self {
            proof: ReadProof {
                boundary: CaptureBoundary::create(root, StatusChangeTime::of(root)),
                root_identity: root_identity(root),
            },
            git: git.and_then(GitIndexSource::snapshot),
        }
    }

    /// The proof these reads give a capture.
    pub(crate) fn proof(&self) -> ReadProof {
        self.proof.clone()
    }

    /// What reading `path` through `file` observed: `before` is the stat the open handle
    /// reported before the read and `after` the one it reported after.
    ///
    /// A file whose stat moved during the read has no identity its bytes are known to
    /// match, so it keeps an unproven stat identity and the next capture reads it again.
    pub(crate) fn record(
        &self,
        path: &ProjectPath,
        file: &fs::File,
        before: FileStat,
        after: FileStat,
    ) -> ReadRecord {
        if before != after {
            return ReadRecord {
                identity: FileIdentity::Stat(before),
                stat: before,
                proven: false,
            };
        }
        if let Some(identity) = self
            .git
            .as_ref()
            .and_then(|git| git.blob(path.as_str(), file))
        {
            return ReadRecord {
                identity,
                stat: before,
                proven: true,
            };
        }
        ReadRecord {
            identity: FileIdentity::Stat(before),
            stat: before,
            proven: self
                .proof
                .boundary
                .is_some_and(|boundary| boundary.proves_old_file(before)),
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
        use std::sync::atomic::AtomicU64;

        let slug = rift_error::errors::index::workspace_revision_exhausted::SLUG;
        let at_the_end = RevisionLineage {
            origin: 1,
            serial: AtomicU64::new(u64::MAX),
            reserved: Mutex::new((u64::MAX, None)),
        };
        assert_eq!(at_the_end.next().expect_err("no serial left").slug(), slug);
        assert_eq!(at_the_end.next().expect_err("still none").slug(), slug);

        // A store cannot record a serial above one this close to the end.
        let directory = tempfile::tempdir().expect("workspace");
        let near_the_end = RevisionLineage {
            origin: 1,
            serial: AtomicU64::new(u64::MAX - 8),
            reserved: Mutex::new((0, Some(directory.path().to_owned()))),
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
        use std::sync::atomic::AtomicU64;

        let directory = tempfile::tempdir().expect("workspace");
        let missing = directory.path().join("absent");
        let lineage = RevisionLineage {
            origin: 1,
            serial: AtomicU64::new(7),
            reserved: Mutex::new((7, Some(missing))),
        };
        assert_eq!(
            lineage.next().expect_err("unrecorded serial").slug(),
            rift_error::errors::index::workspace_filesystem::SLUG
        );
    }
}
