//! Target evidence of logical edges.

use crate::read::{Edge, SourceUnitSpan, SymbolAddress};
use crate::revision::Revision;

pub(crate) fn valid_target_evidence(
    _target: &SymbolAddress,
    contribution: Option<&SourceUnitSpan>,
    release: Option<&Revision>,
) -> bool {
    contribution.is_none_or(|contribution| {
        contribution.range.start <= contribution.range.end
            && contribution.range.end <= 9_007_199_254_740_991
    }) && release.is_none_or(|release| {
        release.release_version().is_some()
            && contribution.is_none_or(|span| {
                release.owner().is_some_and(|owner| {
                    span.unit
                        .released_path()
                        .is_some_and(|(source_owner, _)| source_owner == owner)
                })
            })
    })
}

impl Edge {
    /// Whether the optional target coordinates fit this edge's selected symbol.
    #[must_use]
    pub fn has_valid_target_evidence(&self) -> bool {
        valid_target_evidence(
            &self.to,
            self.target_source.as_ref(),
            self.target_revision.as_ref(),
        )
    }

    /// The identity shared by analyses of the same physical edge.
    #[must_use]
    pub fn identity(&self) -> impl Ord + use<'_> {
        (
            &self.from,
            &self.kind,
            &self.to,
            self.occurrence
                .as_ref()
                .map(|span| (&span.unit, span.range.start, span.range.end)),
            self.target_revision.as_ref(),
        )
    }
}
