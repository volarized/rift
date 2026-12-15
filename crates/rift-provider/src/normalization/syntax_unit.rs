//! Portable answers for source-local syntax keys after normalization.

use std::ops::Range;
use std::sync::{Arc, OnceLock, Weak};

use rift_core::{
    ContributionReference, DeclarationBinding, SourceRevision, SourceUnitId, SymbolResolution,
    TreeRevision,
};

use super::{NormalizedGraph, NormalizedTarget, admitted};
use crate::{PublicationSet, SourceBindings};

/// Normalized target observations for one whole, checked syntax source block.
#[derive(Debug)]
pub struct NormalizedSyntaxUnit<'graph> {
    graph: &'graph NormalizedGraph,
    bindings: SourceBindings<'graph>,
    unit: &'graph SourceUnitId,
    range: Range<usize>,
    rows: OnceLock<Option<UnitRows>>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct UnitRows {
    key: Arc<[u8]>,
    all_positive: bool,
}

/// An in-process receipt for a unit's rows in its exact source publication.
#[derive(Clone, Debug)]
pub struct SyntaxUnitReceipt {
    publication: Weak<PublicationSet>,
    source: SourceRevision,
    tree: TreeRevision,
    range: Range<usize>,
    rows: UnitRows,
}

/// A source block whose current normalized rows match their structural key.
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
            rows: OnceLock::new(),
        })
    }
}

impl<'graph> NormalizedSyntaxUnit<'graph> {
    fn compute(&self) -> Option<UnitRows> {
        let mut key = Vec::new();
        key.push(b'[');
        serde_json::to_writer(&mut key, &self.unit.to_string()).ok()?;
        key.extend_from_slice(b",[");
        let mut all_positive = true;
        for local in 0..self.range.len() {
            let (ordinal, reference, binding) = self.bindings.at(local)?;
            let (state, id) = self
                .graph
                .record_state(self.graph.syntax_record_position(ordinal)?)?;
            let (state, target) = match state {
                SymbolResolution::Established => ("established", Some(id?.as_str())),
                SymbolResolution::Unresolved => ("unresolved", None),
                SymbolResolution::Conflicting => {
                    all_positive = false;
                    ("conflicting", None)
                }
            };
            if local != 0 {
                key.push(b',');
            }
            serde_json::to_writer(
                &mut key,
                &(
                    reference.symbol().as_str(),
                    binding.range().start(),
                    binding.range().end(),
                    state,
                    target,
                ),
            )
            .ok()?;
        }
        key.extend_from_slice(b"]]");
        Some(UnitRows {
            key: key.into(),
            all_positive,
        })
    }

    /// The ordered provider addresses, physical ranges, and normalized targets of this unit.
    /// Publication revisions and the unit's absolute provider positions are excluded.
    #[must_use]
    pub fn key(&self) -> Option<Arc<[u8]>> {
        self.rows
            .get_or_init(|| self.compute())
            .as_ref()
            .map(|rows| Arc::clone(&rows.key))
    }

    /// Records the accepted publication and structural rows for live incremental reuse.
    #[must_use]
    pub fn receipt(&self) -> Option<SyntaxUnitReceipt> {
        Some(SyntaxUnitReceipt {
            publication: Arc::downgrade(self.graph.publications()),
            source: self.graph.source_revision(),
            tree: self.graph.tree_revision(),
            range: self.range.clone(),
            rows: self.rows.get_or_init(|| self.compute()).clone()?,
        })
    }

    /// Carries checked rows across a proven membership update. The original
    /// material must be the same, and every old row must have had a positive bound result.
    #[must_use]
    pub fn carry(&self, previous: &SyntaxUnitReceipt) -> Option<Arc<[u8]>> {
        if !previous.rows.all_positive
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
            .rows
            .get_or_init(|| Some(previous.rows.clone()))
            .as_ref()?;
        (now == &previous.rows).then(|| Arc::clone(&now.key))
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
    pub fn verify(&self, expected: &Arc<[u8]>) -> Option<VerifiedSyntaxUnit<'_, 'graph>> {
        let key = self.key()?;
        (Arc::ptr_eq(&key, expected) || key == *expected).then_some(VerifiedSyntaxUnit(self))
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
