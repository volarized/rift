//! Syntax projected from selected source bytes and metadata.

use crate::read::{ExactKind, SourceExcerpt, SourceUnitSpan, SyntaxElement, SyntaxRegion};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One selected declaration with its location, source, and syntax structure.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionDeclaration {
    /// Unit and byte range of the selected declaration.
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
