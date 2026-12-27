//! Raw captured and released file identities.

use std::{path::Path, sync::Arc};

use rift_protocol::file_identity::FileIdentity;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The captured record that names a file, shared with its parsed facts.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(transparent)]
pub struct FileKey(#[schemars(with = "FileRecord")] Arc<FileRecord>);

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
enum FileRecord {
    Captured {
        path: Option<Vec<u8>>,
        identity: FileIdentity,
        /// How many earlier contents the same stat record named: a rewrite within the clock
        /// resolution of the file system can leave every field of the record as it was.
        #[serde(default, skip_serializing_if = "is_first")]
        rewrite: u32,
    },
    Released {
        release: String,
        version: String,
        path: String,
    },
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes the field by reference"
)]
const fn is_first(rewrite: &u32) -> bool {
    *rewrite == 0
}

impl Serialize for FileKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FileKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        FileRecord::deserialize(deserializer).map(|record| Self(Arc::new(record)))
    }
}

/// A file's captured identity and executable state.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileState {
    key: FileKey,
    executable: bool,
}

impl FileState {
    /// The identity of this file.
    #[must_use]
    pub const fn key(&self) -> &FileKey {
        &self.key
    }

    /// Whether this file is executable.
    #[must_use]
    pub const fn executable(&self) -> bool {
        self.executable
    }
}

impl FileKey {
    /// Retains a Git blob identity or the working file's path and stat record.
    #[must_use]
    pub fn captured(path: &Path, identity: FileIdentity) -> Self {
        Self(Arc::new(FileRecord::Captured {
            path: matches!(identity, FileIdentity::Stat(_))
                .then(|| path.as_os_str().as_encoded_bytes().to_vec()),
            identity,
            rewrite: 0,
        }))
    }

    /// The key of the next content found under the stat record this key holds. A blob and a
    /// released file name one content, so their key stays.
    #[must_use]
    pub fn rewritten(&self) -> Self {
        match self.0.as_ref() {
            FileRecord::Captured {
                path,
                identity: identity @ FileIdentity::Stat(_),
                rewrite,
            } => Self(Arc::new(FileRecord::Captured {
                path: path.clone(),
                identity: *identity,
                rewrite: rewrite.saturating_add(1),
            })),
            FileRecord::Captured { .. } | FileRecord::Released { .. } => self.clone(),
        }
    }

    /// Names one immutable path in a published package release.
    #[must_use]
    pub fn released(release: String, version: String, path: String) -> Self {
        Self(Arc::new(FileRecord::Released {
            release,
            version,
            path,
        }))
    }

    /// Returns the Git or stat record of a captured file, absent for released sources.
    #[must_use]
    pub fn capture_identity(&self) -> Option<FileIdentity> {
        match self.0.as_ref() {
            FileRecord::Captured { identity, .. } => Some(*identity),
            FileRecord::Released { .. } => None,
        }
    }

    /// Retains this file identity together with its executable state.
    #[must_use]
    pub fn file_state(&self, executable: bool) -> FileState {
        FileState {
            key: self.clone(),
            executable,
        }
    }
}

impl get_size2::GetSize for FileKey {
    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        get_size2::GetSize::get_heap_size_with_tracker(&self.0, tracker)
    }
}

impl get_size2::GetSize for FileRecord {
    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        match self {
            Self::Captured { path, .. } => path.get_heap_size_with_tracker(tracker),
            Self::Released {
                release,
                version,
                path,
            } => [release, version, path].into_iter().fold(
                (0usize, tracker),
                |(bytes, tracker), value| {
                    let (heap, tracker) = value.get_heap_size_with_tracker(tracker);
                    (bytes.saturating_add(heap), tracker)
                },
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::file_identity::{FileStat, GitBlobId};

    #[test]
    fn blob_keys_share_across_paths_and_keep_length_and_mode() {
        let id = GitBlobId::from_bytes([7; 20]);
        let key = FileKey::captured(Path::new("one"), FileIdentity::Blob { id, length: 12 });
        assert_eq!(
            key,
            FileKey::captured(Path::new("two"), FileIdentity::Blob { id, length: 12 })
        );
        assert_ne!(
            key,
            FileKey::captured(Path::new("one"), FileIdentity::Blob { id, length: 13 })
        );
        assert_ne!(key.file_state(false), key.file_state(true));
        assert_eq!(key.file_state(false).key(), &key);
        assert!(!key.file_state(false).executable());
        assert!(key.file_state(true).executable());
    }

    #[test]
    fn stat_keys_keep_paths_and_metadata_and_round_trip() {
        let mut stat = FileStat::of(&std::fs::metadata(".").expect("fixture metadata"));
        stat.modified = Some(std::time::UNIX_EPOCH - std::time::Duration::from_nanos(1));
        let key = FileKey::captured(Path::new("one"), FileIdentity::Stat(stat));
        assert_ne!(
            key,
            FileKey::captured(Path::new("two"), FileIdentity::Stat(stat))
        );
        stat.length += 1;
        assert_ne!(
            key,
            FileKey::captured(Path::new("one"), FileIdentity::Stat(stat))
        );
        let rewritten = key.rewritten();
        assert_ne!(rewritten, key);
        assert_ne!(rewritten.rewritten(), rewritten);
        assert_eq!(rewritten.capture_identity(), key.capture_identity());
        for key in [key, rewritten] {
            let stored = serde_json::to_vec(&key).expect("encode key");
            assert_eq!(key, serde_json::from_slice(&stored).expect("decode key"));
        }
    }

    #[test]
    fn released_keys_keep_release_version_and_path() {
        let key = FileKey::released("pkg".into(), "1".into(), "src/lib.rs".into());
        assert_eq!(
            key,
            FileKey::released("pkg".into(), "1".into(), "src/lib.rs".into())
        );
        assert_ne!(
            key,
            FileKey::released("pkg".into(), "2".into(), "src/lib.rs".into())
        );
        assert_ne!(
            key,
            FileKey::released("pkg".into(), "1".into(), "other.rs".into())
        );
    }
    #[test]
    fn retained_keys_charge_a_shared_allocation_once() {
        use get_size2::GetSize as _;
        let key = FileKey::released("pkg".into(), "1".into(), "src/lib.rs".into());
        let (bytes, tracker) =
            key.get_heap_size_with_tracker(get_size2::StandardTracker::default());
        assert!(bytes >= std::mem::size_of::<FileRecord>() + 3 + 1 + 10);
        assert_eq!(key.clone().get_heap_size_with_tracker(tracker).0, 0);
    }
}
