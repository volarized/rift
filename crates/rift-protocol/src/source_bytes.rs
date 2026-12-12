//! Reads bytes and syntax from one selected source address.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::{SourceAddress, SourceNamespace, SourceTarget};
use crate::read::{ExactKind, Language, SyntaxKind, TextRange};
use crate::symbol_read::SymbolUnavailableReason;

/// Optional metadata returned with source bytes.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SourceInclude {
    /// Syntax elements entirely within the requested range.
    Syntax,
}

/// Reads one file or byte range in its selected state.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReadSourceParams {
    /// Address selecting the file state and optional byte range.
    pub uri: SourceAddress,
    /// Metadata to return with the bytes.
    #[serde(
        default,
        deserialize_with = "crate::mcp_projection::deserialize_set",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    #[schemars(schema_with = "crate::mcp_projection::optional_set_schema::<SourceInclude>")]
    pub include: BTreeSet<SourceInclude>,
}

impl ReadSourceParams {
    /// Reads bytes without syntax metadata.
    #[must_use]
    pub fn bytes(uri: SourceAddress) -> Self {
        Self {
            uri,
            include: BTreeSet::new(),
        }
    }
}

/// Bytes of one source, represented as UTF-8 text or base64.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum SourceContent {
    /// UTF-8 source bytes.
    Text {
        /// Resolved address of these bytes.
        uri: SourceAddress,
        /// Content media type.
        #[serde(rename = "mimeType")]
        mime_type: String,
        /// Exact UTF-8 bytes of the selected range.
        text: String,
    },
    /// Source bytes that do not form UTF-8.
    Blob {
        /// Resolved address of these bytes.
        uri: SourceAddress,
        /// Content media type.
        #[serde(rename = "mimeType")]
        mime_type: String,
        /// Base64-encoded bytes of the selected range.
        blob: String,
    },
}

impl SourceContent {
    /// Address of the returned bytes.
    #[must_use]
    pub const fn uri(&self) -> &SourceAddress {
        match self {
            Self::Text { uri, .. } | Self::Blob { uri, .. } => uri,
        }
    }
}

/// One grammar element in the selected file. Offsets refer to the full file.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSyntaxElement {
    /// File address without a byte-range fragment.
    pub unit: SourceAddress,
    /// Established declaration that owns this element, using the shared syntax placement.
    /// Omitted for file syntax outside established declarations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contribution: Option<SourceAddress>,
    /// Zero-based bytes in the file.
    pub range: TextRange,
    /// Grammar that supplied the element.
    pub language: Language,
    /// Grammar kind.
    pub kind: ExactKind,
    /// Portable syntax kinds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<SyntaxKind>,
    /// Pre-order position in the file's syntax table.
    pub index: u64,
    /// Enclosing element's position in this table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
}

/// Source bytes with syntax metadata when the selected context establishes it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRead {
    /// One content entry for the selected range.
    #[schemars(length(min = 1, max = 1))]
    pub contents: Vec<SourceContent>,
    /// Elements entirely in range. An empty list establishes that no elements fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syntax: Option<Vec<SourceSyntaxElement>>,
}

/// A source read or a typed refusal of the selected state.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ReadSourceResult {
    /// Bytes were read from the selected state.
    Read(SourceRead),
    /// Bytes or metadata could not be established.
    Unavailable(SourceUnavailable),
}

/// A typed refusal of a source read.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceUnavailable {
    /// The selected source is unavailable.
    Unavailable {
        /// Cause of unavailability.
        reason: SymbolUnavailableReason,
    },
}

/// Whether an address selects a collected source and its immutable state.
#[must_use]
pub fn is_collected_source(uri: &SourceAddress) -> bool {
    match uri.namespace() {
        SourceNamespace::Cargo
        | SourceNamespace::Pypi
        | SourceNamespace::Npm
        | SourceNamespace::Maven => {
            uri.selector("registry").is_some()
                && uri.selector("package").is_some()
                && uri.selector("revision").is_some()
        }
        SourceNamespace::Stdlib => {
            uri.selector("runtime").is_some() && uri.selector("revision").is_some()
        }
        SourceNamespace::Git => {
            uri.selector("host").is_some()
                && uri.selector("repository").is_some()
                && uri
                    .selector("revision")
                    .is_some_and(crate::revision::is_commit_id)
        }
        SourceNamespace::Url => true,
        SourceNamespace::Local => false,
    }
}

/// Converts an internal source key only after its owner and state were selected.
///
/// # Errors
/// Refuses inconsistent owners, missing registry origins and unsupported source resolvers.
pub fn selected_source_address(
    span: &crate::read::SourceUnitSpan,
    revision: &crate::revision::Revision,
    origin: Option<&crate::identity::ReleaseOrigin>,
) -> Result<SourceAddress, rift_error::RiftError> {
    use crate::identity::{SymbolNamespace, parse_source_unit_identity, source_unit_is_project};
    use crate::revision::RevisionPoint;
    let (owner, path) = parse_source_unit_identity(span.unit.as_str())?;
    let invalid = || {
        rift_error::errors::server::read_invalid()
            .field("uri")
            .violation("source owner and selected state must agree")
            .error()
    };
    let builder = match (owner.as_ref(), revision.point()) {
        (None, RevisionPoint::Tree(_)) if source_unit_is_project(span.unit.as_str())? => {
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path))
        }
        (None, RevisionPoint::Commit(commit)) if source_unit_is_project(span.unit.as_str())? => {
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path))
                .selector("revision", commit)
        }
        (
            None,
            RevisionPoint::Release(selected @ SymbolNamespace::Runtime { runtime }, version),
        ) if is_runtime_stub_source(
            span.unit.as_str(),
            selected,
            &Language::from_identity_segment("python").map_err(|_| invalid())?,
        ) =>
        {
            SourceAddress::builder(SourceNamespace::Stdlib, SourceTarget::Path(path))
                .selector("runtime", runtime)
                .selector("revision", version)
        }
        (Some(SymbolNamespace::Runtime { runtime }), RevisionPoint::Release(selected, version))
            if owner.as_ref() == Some(selected) =>
        {
            SourceAddress::builder(SourceNamespace::Stdlib, SourceTarget::Path(path))
                .selector("runtime", runtime)
                .selector("revision", version)
        }
        (
            Some(SymbolNamespace::Package { manager, name, .. }),
            RevisionPoint::Release(selected, version),
        ) if owner.as_ref() == Some(selected) => {
            let namespace = match manager.as_str() {
                "cargo" => SourceNamespace::Cargo,
                "pypi" => SourceNamespace::Pypi,
                "npm" => SourceNamespace::Npm,
                "maven" => SourceNamespace::Maven,
                _ => return Err(invalid()),
            };
            let registry = origin
                .and_then(crate::identity::ReleaseOrigin::registry)
                .ok_or_else(invalid)?;
            SourceAddress::builder(namespace, SourceTarget::Path(path))
                .selector("registry", registry.as_str())
                .selector("package", name)
                .selector("revision", version)
        }
        _ => return Err(invalid()),
    };
    builder.range(span.range.clone()).build()
}

/// Whether an internal unit is a pinned Python standard-library stub for this runtime.
#[must_use]
pub fn is_runtime_stub_source(
    unit: &str,
    owner: &crate::identity::SymbolAddressNamespace,
    language: &Language,
) -> bool {
    if !matches!(owner, crate::identity::SymbolNamespace::Runtime { runtime } if runtime == "cpython")
        || language.name != "python"
        || language.dialect.is_some()
    {
        return false;
    }
    let Some(path) = unit.strip_prefix("rift://source/external/") else {
        return false;
    };
    let Ok((None, path)) =
        crate::identity::parse_source_unit_identity(&format!("rift://source/external/{path}"))
    else {
        return false;
    };
    let Some((commit, stub)) = path.split_once('/') else {
        return false;
    };
    commit.strip_prefix("typeshed-").is_some_and(|pin| {
        pin.len() == 40
            && pin
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }) && stub.strip_prefix("stdlib/").is_some_and(|path| {
        path.rsplit('/')
            .next()
            .and_then(|file| file.strip_suffix(".pyi"))
            .is_some_and(|name| !name.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        identity::Registry,
        read::{SourceUnitId, SourceUnitSpan},
        revision::Revision,
    };

    #[test]
    fn selected_addresses_require_matching_owner_and_exact_state() {
        let span = |unit: &str| SourceUnitSpan {
            unit: SourceUnitId::parse(unit).expect("internal source unit"),
            range: TextRange { start: 2, end: 9 },
        };
        let local = span("rift://source/project/src/lib.rs");
        let commit =
            Revision::parse(&format!("rift://revision/git/{}", "a".repeat(40))).expect("commit");
        assert_eq!(
            selected_source_address(&local, &commit, None)
                .expect("local commit")
                .to_string(),
            format!(
                "rift://source?namespace=local&revision={}&path=src/lib.rs#2-9",
                "a".repeat(40)
            )
        );
        let release = Revision::parse("rift://revision/cargo/demo@1.0.0").expect("release");
        let package = span("rift://source/cargo/demo/~/src/lib.rs");
        let origin = Registry::parse("crates.io").expect("registry").into();
        let uri =
            selected_source_address(&package, &release, Some(&origin)).expect("package bytes");
        assert_eq!(
            uri.to_string(),
            "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs#2-9"
        );
        assert_eq!(uri.without_range().range(), None);
        assert!(selected_source_address(&package, &release, None).is_err());
        assert!(selected_source_address(&local, &release, Some(&origin)).is_err());
        assert!(selected_source_address(&package, &commit, Some(&origin)).is_err());
        let other = Revision::parse("rift://revision/cargo/other@1.0.0").expect("other owner");
        assert!(selected_source_address(&package, &other, Some(&origin)).is_err());
        let runtime = span("rift://source/stdlib/rust/~/core/src/lib.rs");
        let release =
            Revision::parse("rift://revision/stdlib/rust@1.98.0").expect("runtime release");
        assert_eq!(
            selected_source_address(&runtime, &release, None)
                .expect("runtime bytes")
                .to_string(),
            "rift://source?namespace=stdlib&runtime=rust&revision=1.98.0&path=core/src/lib.rs#2-9"
        );
    }
}
