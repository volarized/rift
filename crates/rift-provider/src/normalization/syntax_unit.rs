//! Portable answers for source-local syntax keys after normalization.

use std::ops::Range;
use std::sync::{Arc, OnceLock, Weak};

use get_size2::{GetSize, GetSizeTracker};
use rift_core::{
    ContributionReference, DeclarationBinding, ProviderSymbolId, SourceRange, SourceRevision,
    SourceUnitId, SymbolResolution, TreeRevision,
};
use rift_protocol::{identity::SymbolAddress, retained_arc_material};

use super::{NormalizedGraph, NormalizedTarget, admitted};
use crate::{PublicationSet, SourceBindings};

/// Normalized target observations for one whole, checked syntax source block.
#[derive(Debug)]
pub struct NormalizedSyntaxUnit<'graph> {
    graph: &'graph NormalizedGraph,
    bindings: SourceBindings<'graph>,
    unit: &'graph SourceUnitId,
    range: Range<usize>,
    key: OnceLock<Option<SyntaxUnitKey>>,
}

/// Ordered provider keys, physical ranges and normalized outcomes for one source unit.
#[derive(Clone, Debug)]
pub struct SyntaxUnitKey {
    unit: SourceUnitId,
    rows: Arc<[Observation]>,
    all_positive: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Observation {
    symbol: ProviderSymbolId,
    range: SourceRange,
    state: SymbolResolution,
    identity: Option<SymbolAddress>,
}

impl PartialEq for SyntaxUnitKey {
    fn eq(&self, other: &Self) -> bool {
        self.unit == other.unit && (Arc::ptr_eq(&self.rows, &other.rows) || self.rows == other.rows)
    }
}

impl Eq for SyntaxUnitKey {}

impl SyntaxUnitKey {
    /// The physical source unit these observations describe.
    #[must_use]
    pub const fn unit(&self) -> &SourceUnitId {
        &self.unit
    }

    /// Retained identity material, counting shared allocations once.
    #[must_use]
    pub fn retained_heap<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (unit, tracker) = self.unit.get_heap_size_with_tracker(tracker);
        let (rows, tracker) = retained_arc_material(&self.rows, tracker, |rows, tracker| {
            rows.iter()
                .fold((0usize, tracker), |(bytes, tracker), row| {
                    let (symbol, tracker) = row.symbol.get_heap_size_with_tracker(tracker);
                    let (identity, tracker) = row.identity.get_heap_size_with_tracker(tracker);
                    (
                        bytes.saturating_add(symbol).saturating_add(identity),
                        tracker,
                    )
                })
        });
        (unit.saturating_add(rows), tracker)
    }
}

/// An in-process receipt for a unit key in its exact source publication.
#[derive(Clone, Debug)]
pub struct SyntaxUnitReceipt {
    publication: Weak<PublicationSet>,
    source: SourceRevision,
    tree: TreeRevision,
    range: Range<usize>,
    key: SyntaxUnitKey,
}

/// A source block whose current normalized rows match a portable key.
#[derive(Debug)]
pub struct VerifiedSyntaxUnit<'view, 'graph>(&'view NormalizedSyntaxUnit<'graph>);

impl NormalizedGraph {
    /// Selects the entire checked block of the sole syntax provider at its current
    /// provider ordinals. An empty, partial, or differently placed block has no receipt.
    #[must_use]
    pub fn syntax_unit(
        &self,
        range: Range<usize>,
        unit: &SourceUnitId,
    ) -> Option<NormalizedSyntaxUnit<'_>> {
        self.ordinals.as_ref()?.records.get(range.clone())?;
        let bindings =
            admitted::sole_provider(self.publications())?.source_bindings(range.clone(), unit)?;
        let unit = bindings.at(0)?.2.unit();
        Some(NormalizedSyntaxUnit {
            graph: self,
            bindings,
            range,
            unit,
            key: OnceLock::new(),
        })
    }
}

impl<'graph> NormalizedSyntaxUnit<'graph> {
    fn compute(&self) -> Option<SyntaxUnitKey> {
        let mut rows = Vec::with_capacity(self.range.len());
        let mut all_positive = true;
        for local in 0..self.range.len() {
            let (ordinal, reference, binding) = self.bindings.at(local)?;
            let (state, identity) = self
                .graph
                .record_state(self.graph.syntax_record_position(ordinal)?)?;
            let identity = match state {
                SymbolResolution::Established => Some(identity?.clone()),
                SymbolResolution::Unresolved => None,
                SymbolResolution::Conflicting => {
                    all_positive = false;
                    None
                }
            };
            rows.push(Observation {
                symbol: reference.symbol().clone(),
                range: binding.range(),
                state,
                identity,
            });
        }
        Some(SyntaxUnitKey {
            unit: self.unit.clone(),
            rows: rows.into(),
            all_positive,
        })
    }

    /// The ordered provider keys, physical ranges and normalized outcomes of this unit.
    /// Publication revisions and the unit's absolute provider positions are excluded.
    #[must_use]
    pub fn key(&self) -> Option<SyntaxUnitKey> {
        self.key.get_or_init(|| self.compute()).clone()
    }

    /// Records the accepted publication under its matching shared key for incremental reuse.
    #[must_use]
    pub fn receipt(&self, key: &SyntaxUnitKey) -> Option<SyntaxUnitReceipt> {
        self.verify(key)?;
        Some(SyntaxUnitReceipt {
            publication: Arc::downgrade(self.graph.publications()),
            source: self.graph.source_revision(),
            tree: self.graph.tree_revision(),
            range: self.range.clone(),
            key: key.clone(),
        })
    }

    /// Carries a checked key across a proven membership update. The original
    /// material must be the same, and every old row must have had a positive bound result.
    #[must_use]
    pub fn carry(&self, previous: &SyntaxUnitReceipt) -> Option<SyntaxUnitKey> {
        if !previous.key.all_positive
            || self
                .graph
                .carried_units_from(&previous.publication)?
                .contains(self.unit)
        {
            return None;
        }
        let set = previous.publication.upgrade()?;
        let before =
            admitted::sole_provider(&set)?.source_bindings(previous.range.clone(), self.unit)?;
        if !self.bindings.same_material(before) {
            return None;
        }
        let now = self
            .key
            .get_or_init(|| Some(previous.key.clone()))
            .as_ref()?;
        (now == &previous.key).then(|| now.clone())
    }

    /// Reopens a previously checked unit in the same immutable publication and applicability
    /// scope. External normalization targets affect edges only. Local record answers and
    /// physical bindings are fixed by these inputs.
    #[must_use]
    pub fn verify_receipt(
        &self,
        receipt: &SyntaxUnitReceipt,
    ) -> Option<VerifiedSyntaxUnit<'_, 'graph>> {
        if receipt.publication.as_ptr() != Arc::as_ptr(self.graph.publications())
            || receipt.source != self.graph.source_revision()
            || receipt.tree != self.graph.tree_revision()
            || receipt.range != self.range
        {
            return None;
        }
        Some(VerifiedSyntaxUnit(self))
    }

    /// Opens positive row lookups after this unit matches the portable receipt.
    #[must_use]
    pub fn verify(&self, expected: &SyntaxUnitKey) -> Option<VerifiedSyntaxUnit<'_, 'graph>> {
        (self.key.get_or_init(|| self.compute()).as_ref()? == expected)
            .then_some(VerifiedSyntaxUnit(self))
    }
}

impl<'graph> VerifiedSyntaxUnit<'_, 'graph> {
    /// Finds the local ordinal of this exact provider reference in the verified unit.
    #[must_use]
    pub fn local(&self, reference: &ContributionReference) -> Option<usize> {
        let unit = self.0;
        let provider = unit.graph.publications().provider(reference.provider())?;
        let ordinal = provider.ordinal(reference.symbol())?;
        let local = ordinal.checked_sub(unit.range.start)?;
        let (_, stored, _) = unit.bindings.at(local)?;
        (reference == stored).then_some(local)
    }

    /// Reconstructs the provider reference, normalized target and physical binding for
    /// this unit-local ordinal. Conflicting or absent rows have no positive result.
    #[must_use]
    pub fn positive(
        &self,
        local: usize,
    ) -> Option<(
        &'graph ContributionReference,
        NormalizedTarget,
        &'graph DeclarationBinding,
    )> {
        let unit = self.0;
        let (ordinal, reference, binding) = unit.bindings.at(local)?;
        let (state, id) = unit
            .graph
            .record_state(unit.graph.syntax_record_position(ordinal)?)?;
        let target = match state {
            SymbolResolution::Established => NormalizedTarget::Symbol(id?.clone()),
            SymbolResolution::Unresolved => NormalizedTarget::Contribution(reference.clone()),
            SymbolResolution::Conflicting => return None,
        };
        Some((reference, target, binding))
    }
}
