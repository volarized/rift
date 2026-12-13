//! Declaration positions in the released sources a position names.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::{SourceAddress, SourceTarget, SymbolAddress};
use crate::read::ExactKind;
use crate::symbol_read::{SymbolBinding, SymbolUnavailableReason};

/// Most positions submitted to one declaration-position read.
pub const SOURCE_POSITIONS_MAX: usize = 1000;
/// Largest line or character offset accepted by the declaration-position surface.
pub const SOURCE_POSITION_MAX: u64 = 2_147_483_647;

/// How a language engine counts characters within a source line.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub enum PositionEncoding {
    /// UTF-8 bytes.
    #[serde(rename = "utf-8")]
    Utf8,
    /// UTF-16 code units.
    #[serde(rename = "utf-16")]
    Utf16,
}

/// One exact position in a whole collected source. Lines end at LF, CRLF or EOF.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourcePosition {
    /// Whole collected file address, including its selected origin and state.
    pub unit: SourceAddress,
    /// Zero-based source line.
    #[schemars(range(min = 0_u64, max = SOURCE_POSITION_MAX))]
    pub line: u64,
    /// Zero-based offset counted using the request's position encoding.
    /// Positions use character boundaries within the decoded line, including its end.
    #[schemars(range(min = 0_u64, max = SOURCE_POSITION_MAX))]
    pub character: u64,
}

/// Finds the declarations holding positions in their selected source states.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FindDeclarationsParams {
    /// Character units negotiated by the engine that supplied the positions.
    pub position_encoding: PositionEncoding,
    /// Positions to answer once, retaining request order.
    #[schemars(length(min = 1, max = SOURCE_POSITIONS_MAX))]
    #[schemars(extend("uniqueItems" = true))]
    pub positions: Vec<SourcePosition>,
}

/// One submitted source position and its exact declaration outcome.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeclarationPositionResult {
    /// An established declaration holds this exact position.
    Found {
        /// Submitted position, unchanged.
        position: SourcePosition,
        /// Language-qualified logical declaration address.
        fqdn: SymbolAddress,
        /// Declaration kind in the provider's vocabulary.
        kind: ExactKind,
        /// Exact declaration source in its selected publication. Unresolved ownership
        /// at the position produces an unavailable result.
        target_source: SourceAddress,
        /// Complete resolver facts distinguishing candidates at the target address.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_binding: Option<SymbolBinding>,
    },
    /// The selected publication establishes no declaration at this position.
    Missing {
        /// Submitted position, unchanged.
        position: SourcePosition,
    },
    /// Presence or absence cannot be established at this exact position.
    Unavailable {
        /// Submitted position, unchanged.
        position: SourcePosition,
        /// Typed cause of unavailability.
        reason: SymbolUnavailableReason,
    },
}

/// One answer per submitted position, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FindDeclarationsResult {
    /// Exact outcomes in request order.
    #[schemars(length(max = SOURCE_POSITIONS_MAX))]
    pub results: Vec<DeclarationPositionResult>,
}

impl SourcePosition {
    /// Checks a whole collected file, its selected state and coordinate bounds.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        crate::source_bytes::is_collected_source(&self.unit)
            && self.unit.range().is_none()
            && matches!(
                self.unit.target(),
                SourceTarget::Path(_) | SourceTarget::Url(_)
            )
            && self.line <= SOURCE_POSITION_MAX
            && self.character <= SOURCE_POSITION_MAX
    }
}

impl FindDeclarationsParams {
    /// Checks batch bounds and selectors before any source is read.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let mut seen = std::collections::HashSet::new();
        !self.positions.is_empty()
            && self.positions.len() <= SOURCE_POSITIONS_MAX
            && self.positions.iter().all(|position| {
                position.is_valid()
                    && seen.insert((position.unit.to_string(), position.line, position.character))
            })
    }
}

impl DeclarationPositionResult {
    /// Submitted position associated with this exact outcome.
    #[must_use]
    pub const fn position(&self) -> &SourcePosition {
        match self {
            Self::Found { position, .. }
            | Self::Missing { position, .. }
            | Self::Unavailable { position, .. } => position,
        }
    }
}

impl FindDeclarationsResult {
    /// Checks ordered outcomes, exact target ranges and agreement of source states.
    #[must_use]
    pub fn is_valid_for(&self, request: &FindDeclarationsParams) -> bool {
        if !request.is_valid() || self.results.len() != request.positions.len() {
            return false;
        }
        self.results
            .iter()
            .zip(&request.positions)
            .all(|(result, position)| {
                result.position() == position
                    && match result {
                        DeclarationPositionResult::Found {
                            kind,
                            target_source,
                            ..
                        } => {
                            crate::source_bytes::is_collected_source(target_source)
                                && matches!(
                                    target_source.target(),
                                    SourceTarget::Path(_) | SourceTarget::Url(_)
                                )
                                && target_source
                                    .range()
                                    .is_some_and(|range| range.start < range.end)
                                && selected_states_agree(&position.unit, target_source)
                                && kind.is_valid()
                        }
                        DeclarationPositionResult::Missing { .. }
                        | DeclarationPositionResult::Unavailable { .. } => true,
                    }
            })
    }
}

/// A source and target in one owner must name the same selected publication. An
/// established stub binding can target another owner; its exact source remains required.
fn selected_states_agree(position: &SourceAddress, target: &SourceAddress) -> bool {
    let owner_keys = ["package", "runtime", "host", "repository"];
    position.namespace() != target.namespace()
        || owner_keys
            .iter()
            .any(|key| position.selector(key) != target.selector(key))
        || ["registry", "revision", "artifact", "submodule"]
            .iter()
            .all(|key| position.selector(key) == target.selector(key))
}

#[cfg(test)]
mod tests;
