use sha2::{Digest as _, Sha256};

/// One file's identity key: a Git blob or stat key, or the SHA-256 of bytes no such key names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileDigest([u8; 32]);

impl FileDigest {
    /// Digests bytes no Git blob or stat record names.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }

    /// The file-state digest of the content this digest names. It folds the 32 digest
    /// bytes and the executable bit, so a caller holding the content digest never reads
    /// the file bytes again.
    #[must_use]
    pub fn file_state(self, executable: bool) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(self.0);
        hasher.update([u8::from(executable)]);
        Self(hasher.finalize().into())
    }

    /// The digest's bytes, as workspace identity material absorbs them.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The digest [`Self::as_bytes`] returned, read back from a store that recorded it.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The wire form of this digest: its first
    /// [`DIGEST_WIRE_CHARS`](crate::constants::DIGEST_WIRE_CHARS) lowercase hex characters.
    #[must_use]
    pub fn wire(&self) -> rift_protocol::read::Digest {
        use std::fmt::Write as _;

        let wire_chars = crate::constants::DIGEST_WIRE_CHARS;
        let mut rendered = String::with_capacity(wire_chars);
        for byte in self.0.iter().take(wire_chars.div_ceil(2)) {
            write!(&mut rendered, "{byte:02x}").expect("String accepts formatted bytes");
        }
        rendered.truncate(wire_chars);
        rift_protocol::read::Digest(rendered)
    }
}

#[cfg(test)]
mod tests {
    use super::FileDigest;

    #[test]
    fn a_file_state_keeps_bytes_and_executable_state_distinct() {
        for bytes in [b"".as_slice(), b"abc", "café\n".as_bytes()] {
            let content = FileDigest::of(bytes);
            let states = [false, true].map(|executable| content.file_state(executable));
            assert_ne!(states[0].as_bytes(), content.as_bytes());
            assert_ne!(states[1].as_bytes(), content.as_bytes());
            assert_ne!(states[0], states[1]);
        }
    }

    #[test]
    fn a_digest_read_back_from_its_bytes_is_the_digest_recorded() {
        let recorded = FileDigest::of(b"pub fn beacon() {}\n");
        assert_eq!(FileDigest::from_bytes(*recorded.as_bytes()), recorded);
    }
}
