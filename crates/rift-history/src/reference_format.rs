//! Git's configured reference storage, read before any commit access.

use rift_error::{RiftError, errors};

/// Git's reference storage setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReferenceFormat {
    Files,
    Reftable,
}

impl ReferenceFormat {
    /// Classifies the setting at the Git configuration boundary.
    pub(crate) fn of(repository: &gix::Repository) -> Self {
        const REF_STORAGE: &str = "extensions.refStorage";
        match repository
            .config_snapshot()
            .string(REF_STORAGE)
            .as_ref()
            .map(|value| value.as_slice())
        {
            Some(b"reftable") => Self::Reftable,
            _ => Self::Files,
        }
    }

    /// Refuses commit access before the file-based reader opens a reference.
    pub(crate) fn require_history(self) -> Result<(), RiftError> {
        match self {
            Self::Files => Ok(()),
            Self::Reftable => errors::history::reference_format().fail(),
        }
    }
}
