//! Structural documentation identities.

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rift_protocol::canonical::canonical_json;
use rift_protocol::documentation::{
    DocumentationContentIdentity, DocumentationRecordKey, DocumentationSourceIdentity,
};
use serde::Serialize;

use super::input::validate_identity;
use rift_error::{RiftError, errors};

/// Returns one baseline document identity for a validated content owner.
///
/// A regular project path or package source unit keeps its existing identity. A notebook
/// cell uses a control-character namespace unavailable to project paths and percent-encoded
/// canonical identity bytes, so cell identity cannot collide with a regular source.
///
/// # Errors
///
/// Returns a typed refusal when identity is invalid, encoding fails, or the ranking identity
/// bound is exceeded.
pub fn content_owner_identity(
    identity: &DocumentationContentIdentity,
) -> Result<String, RiftError> {
    validate_identity(identity)?;
    let Some(_cell) = &identity.cell else {
        return Ok(match &identity.source {
            DocumentationSourceIdentity::Project { path } => path.0.clone(),
            DocumentationSourceIdentity::Package { unit } => unit.to_string(),
        });
    };
    let serialized = canonical_json(identity).map_err(|error| {
        errors::analysis::documentation_encoding_failed()
            .field("owner_identity")
            .source(error)
            .error()
    })?;
    let encoded = utf8_percent_encode(&serialized, NON_ALPHANUMERIC);
    let owner = format!("\u{1f}documentation-cell/{encoded}");
    rift_ranking::DocumentIdentity::new(owner.clone()).map_err(|error| {
        errors::analysis::documentation_limit_exceeded()
            .field("owner_identity")
            .source(error)
            .error()
    })?;
    Ok(owner)
}

/// Returns one bounded baseline chunk identity for a content owner.
///
/// Chunk ordinals follow source order. The notebook owner namespace keeps these identities
/// apart from regular file and source-unit identities.
///
/// # Errors
///
/// Returns a typed refusal when owner identity is invalid or the ranking identity bound is
/// exceeded.
pub fn content_chunk_identity(
    identity: &DocumentationContentIdentity,
    ordinal: u32,
) -> Result<String, RiftError> {
    let owner = content_owner_identity(identity)?;
    let chunk = format!("{owner}#chunk/{ordinal}");
    rift_ranking::DocumentIdentity::new(chunk.clone()).map_err(|error| {
        errors::analysis::documentation_limit_exceeded()
            .field("chunk_identity")
            .source(error)
            .error()
    })?;
    Ok(chunk)
}

pub(super) fn record_key(value: &impl Serialize) -> Result<DocumentationRecordKey, RiftError> {
    serde_json::to_string(value)
        .map(DocumentationRecordKey)
        .map_err(|error| {
            errors::analysis::documentation_encoding_failed()
                .field("documentation")
                .source(error)
                .error()
        })
}

pub(super) fn is_record_key(value: &DocumentationRecordKey) -> bool {
    serde_json::from_str::<Vec<serde_json::Value>>(&value.0).is_ok_and(|parts| !parts.is_empty())
}

#[cfg(test)]
pub(crate) fn fixture_key(address: &[u8]) -> DocumentationRecordKey {
    record_key(&address).expect("fixture structural address")
}

pub(super) fn is_derivation_revision(value: &rift_protocol::read::DerivationRevision) -> bool {
    rift_protocol::revision::Revision::tree(&value.0).is_ok()
}

#[cfg(test)]
mod tests {
    use rift_protocol::documentation::{
        DocumentationContentIdentity, DocumentationSourceIdentity, NotebookCell,
        NotebookCellIdentity, NotebookCellKind,
    };
    use rift_protocol::read::{ProjectPath, SourceAddress};

    use super::content_owner_identity;

    #[test]
    fn regular_content_owner_keeps_existing_identity() {
        let identity = DocumentationContentIdentity {
            source: DocumentationSourceIdentity::Package {
                unit: SourceAddress::parse(
                    "rift://source?namespace=cargo&package=beacon&path=README.md",
                )
                .expect("source address"),
            },
            cell: None,
        };

        assert_eq!(
            content_owner_identity(&identity).expect("owner identity"),
            "rift://source?namespace=cargo&package=beacon&path=README.md"
        );
    }

    #[test]
    fn regular_project_content_owner_keeps_project_path() {
        let identity = DocumentationContentIdentity {
            source: DocumentationSourceIdentity::Project {
                path: ProjectPath("docs/guide.md".to_owned()),
            },
            cell: None,
        };

        assert_eq!(
            content_owner_identity(&identity).expect("owner identity"),
            "docs/guide.md"
        );
    }

    #[test]
    fn notebook_cells_use_canonical_distinct_identity_namespace() {
        let owner = |index| DocumentationContentIdentity {
            source: DocumentationSourceIdentity::Project {
                path: ProjectPath("notebooks/guide.ipynb".to_owned()),
            },
            cell: Some(NotebookCell {
                identity: NotebookCellIdentity::Indexed { index },
                kind: NotebookCellKind::Markdown,
            }),
        };

        let first = content_owner_identity(&owner(1)).expect("first cell");
        let second = content_owner_identity(&owner(2)).expect("second cell");

        assert_ne!(first, second);
        assert!(first.starts_with('\u{1f}'));
        assert!(rift_core::ProjectPath::new(first).is_err());
    }
}
