//! Target evidence of logical edges.

use crate::read::{Edge, SourceUnitSpan, SymbolFqdn};
use crate::revision::Revision;

pub(crate) fn valid_target_evidence(
    target: &SymbolFqdn,
    contribution: Option<&SourceUnitSpan>,
    release: Option<&Revision>,
) -> bool {
    contribution.is_none_or(|contribution| {
        contribution.range.start <= contribution.range.end
            && contribution.range.end <= 9_007_199_254_740_991
            && crate::identity::parse_source_unit_identity(contribution.unit.as_str()).is_ok()
    }) && release.is_none_or(|release| {
        release.release_version().is_some() && release.answers_for_symbol(target)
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
