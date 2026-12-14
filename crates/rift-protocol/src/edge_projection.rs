//! Read projection of producer rows into logical edges.

use std::collections::BTreeMap;

use crate::read::{Edge, ExactKind, SourceAddress, SourceUnitSpan, SymbolAddress};
use crate::revision::Revision;

type EdgeIdentity = (
    SymbolAddress,
    ExactKind,
    SymbolAddress,
    Option<(SourceAddress, u64, u64)>,
    Option<Revision>,
);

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

    /// Merges producer rows by endpoints, exact kind, occurrence and target release.
    /// The first row supplies evidence in first-seen order. A later row can supply an
    /// absent target contribution. `providers` is the sorted set from every row.
    /// Work is O(n log n) for the caller's bounded input of n rows.
    #[must_use]
    pub fn merged(edges: impl IntoIterator<Item = Self>) -> Vec<Self> {
        let mut positions = BTreeMap::<EdgeIdentity, usize>::new();
        let mut merged: Vec<Self> = Vec::new();
        for edge in edges {
            let key = (
                edge.from.clone(),
                edge.kind.clone(),
                edge.to.clone(),
                edge.occurrence
                    .as_ref()
                    .map(|span| (span.unit.clone(), span.range.start, span.range.end)),
                edge.target_revision.clone(),
            );
            if let Some(position) = positions.get(&key) {
                let existing = &mut merged[*position];
                existing.providers.extend(edge.providers);
                if existing.target_source.is_none() {
                    existing.target_source = edge.target_source;
                }
            } else {
                positions.insert(key, merged.len());
                merged.push(edge);
            }
        }
        merged
    }
}
