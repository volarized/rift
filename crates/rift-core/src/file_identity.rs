//! What names one file's content without reading its bytes.
//!
//! A tracked file whose working-tree stat equals its Git index entry holds the blob Git
//! already hashed, so its blob id names the content. Every other file is named by its
//! stat record: a write moves the modification and status change times, so an unchanged
//! record that predates the read names the bytes that read saw.

use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};

use crate::FileDigest;

/// The file metadata a capture compares before it reads a path again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileStat {
    /// The file's length in bytes.
    pub length: u64,
    /// The modification time, when the platform records one.
    pub modified: Option<SystemTime>,
    /// The creation time, when the platform records one.
    pub created: Option<SystemTime>,
    /// Whether the permissions forbid writes.
    pub readonly: bool,
    /// The unix fields a rewrite moves while it keeps the length and restores the
    /// modification time.
    #[cfg(unix)]
    pub status: UnixStatus,
}

/// The unix stat fields a rewrite moves while it keeps the length and restores the
/// modification time.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UnixStatus {
    /// The device holding the file.
    pub device: u64,
    /// The status change time's whole seconds.
    pub changed_seconds: i64,
    /// The status change time's nanoseconds.
    pub changed_nanoseconds: i64,
    /// The inode number.
    pub inode: u64,
    /// The file mode, type and permission bits.
    pub mode: u32,
}

impl FileStat {
    /// The stat record `metadata` reports.
    #[must_use]
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            length: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            readonly: metadata.permissions().readonly(),
            #[cfg(unix)]
            status: UnixStatus::of(metadata),
        }
    }

    /// Whether the record names an executable file: any execute bit on unix, never
    /// elsewhere.
    #[cfg(unix)]
    #[must_use]
    pub const fn executable(&self) -> bool {
        self.status.mode & 0o111 != 0
    }

    /// Whether the record names an executable file: any execute bit on unix, never
    /// elsewhere.
    #[cfg(not(unix))]
    #[must_use]
    pub const fn executable(&self) -> bool {
        false
    }

    /// The record's fields in one fixed layout, as a stat digest absorbs them.
    fn absorb(&self, hasher: &mut Sha256) {
        hasher.update(self.length.to_le_bytes());
        absorb_time(hasher, self.modified);
        absorb_time(hasher, self.created);
        hasher.update([u8::from(self.readonly)]);
        #[cfg(unix)]
        {
            hasher.update(self.status.device.to_le_bytes());
            hasher.update(self.status.changed_seconds.to_le_bytes());
            hasher.update(self.status.changed_nanoseconds.to_le_bytes());
            hasher.update(self.status.inode.to_le_bytes());
            hasher.update(self.status.mode.to_le_bytes());
        }
    }
}

#[cfg(unix)]
impl UnixStatus {
    /// The unix fields `metadata` reports.
    #[must_use]
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;

        Self {
            device: metadata.dev(),
            changed_seconds: metadata.ctime(),
            changed_nanoseconds: metadata.ctime_nsec(),
            inode: metadata.ino(),
            mode: metadata.mode(),
        }
    }
}

fn absorb_time(hasher: &mut Sha256, time: Option<SystemTime>) {
    match time.map(|time| time.duration_since(UNIX_EPOCH)) {
        None => hasher.update([0]),
        Some(Ok(after)) => {
            hasher.update([1]);
            hasher.update(after.as_secs().to_le_bytes());
            hasher.update(after.subsec_nanos().to_le_bytes());
        }
        Some(Err(before)) => {
            hasher.update([2]);
            hasher.update(before.duration().as_secs().to_le_bytes());
            hasher.update(before.duration().subsec_nanos().to_le_bytes());
        }
    }
}

/// One Git object id, as the Git index records it for a blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitBlobId([u8; 20]);

impl GitBlobId {
    /// The id whose bytes are `bytes`.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    /// The id's bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }
}

impl std::fmt::Display for GitBlobId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// What names one file's content without reading its bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileIdentity {
    /// A tracked file whose working-tree stat equals its Git index entry, and whose entry
    /// is not racy: its modification time precedes the index file's. The blob id names
    /// the content Git hashed when it staged the file.
    Blob {
        /// The blob id the Git index entry records.
        id: GitBlobId,
        /// The working-tree file's length in bytes.
        length: u64,
    },
    /// Every other file: the stat record observed when the bytes were read.
    Stat(FileStat),
}

/// Leads the digest of a blob identity.
const BLOB_TAG: u8 = 1;
/// Leads the stat-digest material of a stat identity.
const STAT_TAG: u8 = 2;
/// Leads the stat-digest material of a stat identity no boundary proved old.
const UNPROVEN_TAG: u8 = 3;

impl FileIdentity {
    /// The working-tree length this identity records.
    #[must_use]
    pub const fn length(&self) -> u64 {
        match self {
            Self::Blob { length, .. } => *length,
            Self::Stat(stat) => stat.length,
        }
    }

    /// The content key this identity names, without reading the file.
    ///
    /// A blob identity lays its id and length out directly, so the same tracked content
    /// keys the same in every worktree. A stat identity digests its stat record, never the
    /// file bytes; `unproven` carries a value unique to one read when no boundary proved the
    /// stat older than that read, so a same-tick rewrite never shares the key.
    #[must_use]
    pub fn digest(&self, unproven: Option<u64>) -> FileDigest {
        match self {
            Self::Blob { id, length } => {
                let mut bytes = [0_u8; 32];
                bytes[0] = BLOB_TAG;
                bytes[1..21].copy_from_slice(id.as_bytes());
                bytes[21..29].copy_from_slice(&length.to_le_bytes());
                FileDigest::from_bytes(bytes)
            }
            Self::Stat(stat) => {
                let mut hasher = Sha256::new();
                match unproven {
                    None => hasher.update([STAT_TAG]),
                    Some(read) => {
                        hasher.update([UNPROVEN_TAG]);
                        hasher.update(read.to_le_bytes());
                    }
                }
                stat.absorb(&mut hasher);
                FileDigest::from_bytes(hasher.finalize().into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FileIdentity, FileStat, GitBlobId};

    fn stat_of(bytes: &[u8]) -> FileStat {
        let directory = tempfile_directory();
        let path = directory.join("file");
        std::fs::write(&path, bytes).expect("fixture file");
        let stat = FileStat::of(&std::fs::metadata(&path).expect("fixture stat"));
        std::fs::remove_dir_all(directory).expect("remove fixture");
        stat
    }

    fn tempfile_directory() -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "rift-core-identity-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("fixture directory");
        directory
    }

    #[test]
    fn a_blob_digest_lays_out_its_id_and_length() {
        let id = GitBlobId::from_bytes([7; 20]);
        let identity = FileIdentity::Blob { id, length: 12 };
        let digest = identity.digest(None);
        assert_eq!(digest.as_bytes()[0], 1);
        assert_eq!(&digest.as_bytes()[1..21], id.as_bytes());
        assert_eq!(identity.digest(Some(3)), digest, "a blob is never unproven");
        assert_ne!(
            FileIdentity::Blob { id, length: 13 }.digest(None),
            digest,
            "a working length that differs keys differently"
        );
        assert_eq!(id.to_string(), "07".repeat(20));
    }

    #[test]
    fn a_stat_digest_moves_with_the_stat_and_with_each_unproven_read() {
        let stat = stat_of(b"one");
        let identity = FileIdentity::Stat(stat);
        assert_eq!(identity.digest(None), identity.digest(None));
        assert_ne!(identity.digest(Some(1)), identity.digest(None));
        assert_ne!(identity.digest(Some(1)), identity.digest(Some(2)));
        let mut grown = stat;
        grown.length += 1;
        assert_ne!(
            FileIdentity::Stat(grown).digest(None),
            identity.digest(None)
        );
        assert_eq!(identity.length(), 3);
    }
}
