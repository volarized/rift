//! Declarations returned by the contributions tool and global API.

use crate::read::{ExactKind, SourceExcerpt, SourceUnitSpan, SyntaxElement, SyntaxRegion};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One contribution with its location, source, and syntax structure.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionDeclaration {
    /// Unit and byte range of the contribution at the answer's `revision`.
    pub span: SourceUnitSpan,
    /// Kind of the declaration in the provider's vocabulary.
    pub kind: ExactKind,
    /// The declaration's location and exact source.
    pub source: SourceExcerpt,
    /// Named regions supplied by the syntax provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<SyntaxRegion>,
    /// The declaration's syntax structure.
    pub syntax: Vec<SyntaxElement>,
}
