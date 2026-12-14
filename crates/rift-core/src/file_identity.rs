//! The content key a file identity names without reading the file.

use sha2::{Digest as _, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::FileDigest;
use rift_protocol::file_identity::{FileIdentity, FileStat};

/// Leads the digest of a blob identity.
const BLOB_TAG: u8 = 1;
/// Leads the stat-digest material of a stat identity.
const STAT_TAG: u8 = 2;

impl FileDigest {
    /// The content key `identity` names, without reading the file.
    ///
    /// A blob identity lays its id and length out directly, so the same tracked content
    /// keys the same in every worktree. A stat identity digests its stat record, never the
    /// file bytes. The key of a stat names the bytes only when a boundary proved the stat
    /// older than the read that saw them; a caller holding an unproven stat keys the file
    /// by its content instead.
    #[must_use]
    pub fn of_identity(identity: FileIdentity) -> Self {
        match identity {
            FileIdentity::Blob { id, length } => {
                let mut bytes = [0_u8; 32];
                bytes[0] = BLOB_TAG;
                bytes[1..21].copy_from_slice(id.as_bytes());
                bytes[21..29].copy_from_slice(&length.to_le_bytes());
                Self::from_bytes(bytes)
            }
            FileIdentity::Stat(stat) => {
                let mut hasher = Sha256::new();
                hasher.update([STAT_TAG]);
                absorb_stat(&mut hasher, &stat);
                Self::from_bytes(hasher.finalize().into())
            }
        }
    }
}

/// The record's fields in one fixed layout, as a stat digest absorbs them.
fn absorb_stat(hasher: &mut Sha256, stat: &FileStat) {
    hasher.update(stat.length.to_le_bytes());
    absorb_time(hasher, stat.modified);
    absorb_time(hasher, stat.created);
    hasher.update([u8::from(stat.readonly)]);
    #[cfg(unix)]
    {
        hasher.update(stat.status.device.to_le_bytes());
        hasher.update(stat.status.changed_seconds.to_le_bytes());
        hasher.update(stat.status.changed_nanoseconds.to_le_bytes());
        hasher.update(stat.status.inode.to_le_bytes());
        hasher.update(stat.status.mode.to_le_bytes());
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

#[cfg(test)]
mod tests {
    use crate::FileDigest;
    use rift_protocol::file_identity::{FileIdentity, FileStat, GitBlobId};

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
        let digest = FileDigest::of_identity(FileIdentity::Blob { id, length: 12 });
        assert_eq!(digest.as_bytes()[0], 1);
        assert_eq!(&digest.as_bytes()[1..21], id.as_bytes());
        assert_ne!(
            FileDigest::of_identity(FileIdentity::Blob { id, length: 13 }),
            digest,
            "a working length that differs keys differently"
        );
    }

    #[test]
    fn a_stat_digest_moves_with_the_stat() {
        let stat = stat_of(b"one");
        let identity = FileIdentity::Stat(stat);
        assert_eq!(
            FileDigest::of_identity(identity),
            FileDigest::of_identity(identity)
        );
        let mut grown = stat;
        grown.length += 1;
        assert_ne!(
            FileDigest::of_identity(FileIdentity::Stat(grown)),
            FileDigest::of_identity(identity)
        );
        assert_eq!(identity.length(), 3);
    }
}
