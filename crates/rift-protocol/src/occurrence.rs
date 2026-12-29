//! Stored physical occurrences and their original provider evidence.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    identity::{SourceAddress, SourceTarget, SymbolAddress},
    producer::FactProducer,
    read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind},
    symbol_read::SymbolBinding,
};

/// Most encoded bytes in one provider-established physical occurrence key.
pub const OCCURRENCE_KEY_BYTES_MAX: usize = 8192;

/// Stable candidate membership encoded in an occurrence publication.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OccurrenceCandidate {
    /// Logical symbol address of the owning candidate.
    pub owner: SymbolAddress,
    /// Complete resolver facts distinguishing this candidate.
    pub binding: SymbolBinding,
    /// Provider of the stable representative member.
    pub provider: String,
    /// Provider-local representative member, independent of publication ordinals.
    pub member: String,
}

/// One admitted owning contribution, independent of the physical occurrence's coordinates.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OccurrenceOwner {
    /// Established candidate containing this contribution.
    pub candidate: OccurrenceCandidate,
    /// Public address of the owning candidate.
    pub symbol: SymbolAddress,
    /// Original provider member within the candidate.
    pub provider: String,
    /// Original provider-local contribution member.
    pub member: String,
    /// Exact contribution address, including fileless origins.
    pub source: SourceAddress,
}

/// Target candidate and exact contribution or callable scope established by a provider.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OccurrenceTarget {
    /// Established target candidate.
    pub candidate: OccurrenceCandidate,
    /// Public address of the target candidate.
    pub symbol: SymbolAddress,
    /// Exact enclosing target contribution, when established.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceAddress>,
    /// Selected package or runtime release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<crate::revision::Revision>,
    /// Exact callable or local declaration, including generated fileless scopes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SourceAddress>,
}

/// One provider claim about a physical use, with optional established ownership.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StoredOccurrence {
    /// Original byte range or established fileless occurrence origin.
    pub source: SourceAddress,
    /// Provider-established occurrence identity shared only for the same physical use.
    /// Distinct expansions at one authored range carry distinct keys.
    pub key: String,
    /// Established source contribution. Absence preserves an ownerless search use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<OccurrenceOwner>,
    /// Established candidate and any exact target coordinates.
    pub target: OccurrenceTarget,
    /// Relation in the provider's exact vocabulary.
    pub kind: ExactKind,
    /// Portable relations established by this claim. Empty retains unmapped exact kinds.
    pub kinds: Vec<EdgeKind>,
    /// Analysis that supplied this claim.
    pub provider: EdgeProvider,
    /// Exact nonzero revision of the supplying analysis publication.
    pub provider_revision: u64,
    /// Supplied external producer name and revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<FactProducer>,
    /// How the provider established this claim.
    pub derivation: EdgeDerivation,
    /// Finite heuristic confidence from zero to one; absent for other derivations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}

impl StoredOccurrence {
    /// Checks physical coordinates and evidence before publication or after decoding.
    #[must_use]
    pub fn has_valid_evidence(&self) -> bool {
        let physical = exact_source(&self.source)
            && self
                .owner
                .as_ref()
                .is_none_or(|owner| exact_source(&owner.source))
            && self.target.source.as_ref().is_none_or(exact_source)
            && self.target.scope.as_ref().is_none_or(exact_source);
        let key = !self.key.is_empty()
            && self.key.len() <= OCCURRENCE_KEY_BYTES_MAX
            && !self.key.chars().any(char::is_control);
        let confidence = self.confidence.is_none_or(|value| {
            self.derivation == EdgeDerivation::Heuristic
                && value.is_finite()
                && (0.0..=1.0).contains(&value)
        });
        let unique = self
            .kinds
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            == self.kinds.len();
        physical
            && key
            && confidence
            && unique
            && self.provider_revision > 0
            && self.kind.is_valid()
    }
}

fn exact_source(source: &SourceAddress) -> bool {
    source.range().is_some() || matches!(source.target(), SourceTarget::Key(_))
}
