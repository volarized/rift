//! What names one file's content without reading its bytes.
//!
//! A tracked file whose working-tree stat equals its Git index entry holds the blob Git
//! already hashed, so its blob id names the content. Every other file is named by its
//! stat record: a write moves the modification and status change times, so an unchanged
//! record that predates the read names the bytes that read saw.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// The file metadata a capture compares before it reads a path again.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
pub struct FileStat {
    /// The file's length in bytes.
    pub length: u64,
    /// The modification time, when the platform records one.
    #[serde(
        serialize_with = "serialize_time",
        deserialize_with = "deserialize_time"
    )]
    #[schemars(with = "Option<(bool, u64, u32)>")]
    pub modified: Option<SystemTime>,
    /// The creation time, when the platform records one.
    #[serde(
        serialize_with = "serialize_time",
        deserialize_with = "deserialize_time"
    )]
    #[schemars(with = "Option<(bool, u64, u32)>")]
    pub created: Option<SystemTime>,
    /// Whether the permissions forbid writes.
    pub readonly: bool,
    /// The unix fields a rewrite moves while it keeps the length and restores the
    /// modification time.
    #[cfg(unix)]
    pub status: UnixStatus,
}

#[expect(
    clippy::ref_option,
    reason = "serde passes optional fields by reference"
)]
fn serialize_time<S: serde::Serializer>(
    time: &Option<SystemTime>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    time.map(|time| match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => (false, duration.as_secs(), duration.subsec_nanos()),
        Err(before) => (
            true,
            before.duration().as_secs(),
            before.duration().subsec_nanos(),
        ),
    })
    .serialize(serializer)
}

fn deserialize_time<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<SystemTime>, D::Error> {
    let value = Option::<(bool, u64, u32)>::deserialize(deserializer)?;
    value
        .map(|(before, seconds, nanos)| {
            if nanos >= 1_000_000_000 {
                return Err(serde::de::Error::custom("invalid time nanoseconds"));
            }
            let duration = std::time::Duration::new(seconds, nanos);
            let time = if before {
                std::time::UNIX_EPOCH.checked_sub(duration)
            } else {
                std::time::UNIX_EPOCH.checked_add(duration)
            };
            time.ok_or_else(|| serde::de::Error::custom("file time outside platform range"))
        })
        .transpose()
}

/// The unix stat fields a rewrite moves while it keeps the length and restores the
/// modification time.
#[cfg(unix)]
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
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

/// One Git object id, as the Git index records it for a blob.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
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
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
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

impl FileIdentity {
    /// The working-tree length this identity records.
    #[must_use]
    pub const fn length(&self) -> u64 {
        match self {
            Self::Blob { length, .. } => *length,
            Self::Stat(stat) => stat.length,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FileIdentity, FileStat, GitBlobId};

    #[test]
    fn stat_serialization_keeps_times_on_both_sides_of_the_epoch() {
        // One tick of the coarsest platform clock: Windows counts file times in 100 ns.
        let tick = std::time::Duration::from_nanos(100);
        let mut stat = FileStat::of(&std::fs::metadata(".").expect("metadata"));
        stat.modified = Some(std::time::UNIX_EPOCH - tick);
        stat.created = Some(std::time::UNIX_EPOCH + tick);
        let captured = serde_json::to_value(stat).expect("stat identity");
        assert_eq!(captured["modified"], serde_json::json!([true, 0, 100]));
        assert_eq!(captured["created"], serde_json::json!([false, 0, 100]));
    }

    #[test]
    fn an_identity_reports_its_working_length() {
        let id = GitBlobId::from_bytes([7; 20]);
        assert_eq!(FileIdentity::Blob { id, length: 12 }.length(), 12);
        assert_eq!(id.to_string(), "07".repeat(20));
        let stat = FileStat::of(&std::fs::metadata(".").expect("a stat record"));
        assert_eq!(FileIdentity::Stat(stat).length(), stat.length);
        for identity in [
            FileIdentity::Blob { id, length: 12 },
            FileIdentity::Stat(stat),
        ] {
            let encoded = serde_json::to_vec(&identity).expect("encode identity");
            assert_eq!(
                serde_json::from_slice::<FileIdentity>(&encoded).expect("decode identity"),
                identity
            );
        }
    }
}
