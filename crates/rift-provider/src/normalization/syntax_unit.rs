//! Portable answers for source-local syntax keys after normalization.

use std::ops::Range;
use std::sync::{Arc, OnceLock, Weak};

use rift_core::{
    ContributionReference, DeclarationBinding, FileDigest, SourceRevision, SourceUnitId,
    SymbolResolution, TreeRevision,
};
use sha2::{Digest as _, Sha256};

use super::{NormalizedGraph, NormalizedTarget, admitted};
use crate::{PublicationSet, SourceBindings};

/// Normalized target observations for one whole, checked syntax source block.
#[derive(Debug)]
pub struct NormalizedSyntaxUnit<'graph> {
    graph: &'graph NormalizedGraph,
    bindings: SourceBindings<'graph>,
    unit: &'graph SourceUnitId,
    range: Range<usize>,
    fingerprint: OnceLock<Option<Fingerprint>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Fingerprint {
    digest: FileDigest,
    all_positive: bool,
}

/// An in-process receipt for a unit fingerprint in its exact source publication.
#[derive(Clone, Debug)]
pub struct SyntaxUnitReceipt {
    publication: Weak<PublicationSet>,
    source: SourceRevision,
    tree: TreeRevision,
    range: Range<usize>,
    fingerprint: Fingerprint,
}

/// A source block whose current normalized rows match a portable fingerprint.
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
            fingerprint: OnceLock::new(),
        })
    }
}

impl<'graph> NormalizedSyntaxUnit<'graph> {
    fn compute(&self) -> Option<Fingerprint> {
        let mut sum = Sha256::new();
        sum.update(b"rift/normalized-syntax-unit/v1\0");
        field(&mut sum, b"syntax")?;
        field(&mut sum, self.unit.to_string().as_bytes())?;
        sum.update(u64::try_from(self.range.len()).ok()?.to_le_bytes());
        let mut all_positive = true;
        for local in 0..self.range.len() {
            let (ordinal, reference, binding) = self.bindings.at(local)?;
            field(&mut sum, reference.symbol().as_str().as_bytes())?;
            sum.update(binding.range().start().to_le_bytes());
            sum.update(binding.range().end().to_le_bytes());
            let (state, id) = self
                .graph
                .record_state(self.graph.syntax_record_position(ordinal)?)?;
            match state {
                SymbolResolution::Established => {
                    sum.update([1]);
                    field(&mut sum, id?.as_str().as_bytes())?;
                }
                SymbolResolution::Unresolved => sum.update([2]),
                SymbolResolution::Conflicting => {
                    sum.update([3]);
                    all_positive = false;
                }
            }
        }
        Some(Fingerprint {
            digest: FileDigest::from_bytes(sum.finalize().into()),
            all_positive,
        })
    }

    /// Hashes the ordered provider keys, physical ranges, and normalized outcomes of this unit.
    /// Publication revisions and the unit's absolute provider positions are excluded.
    #[must_use]
    pub fn fingerprint(&self) -> Option<FileDigest> {
        self.fingerprint
            .get_or_init(|| self.compute())
            .map(|fingerprint| fingerprint.digest)
    }

    /// Records the accepted publication and the fingerprint for live incremental reuse.
    #[must_use]
    pub fn receipt(&self) -> Option<SyntaxUnitReceipt> {
        Some(SyntaxUnitReceipt {
            publication: Arc::downgrade(self.graph.publications()),
            source: self.graph.source_revision(),
            tree: self.graph.tree_revision(),
            range: self.range.clone(),
            fingerprint: (*self.fingerprint.get_or_init(|| self.compute()))?,
        })
    }

    /// Carries a checked fingerprint across a proven membership update. The original
    /// material must be the same, and every old row must have had a positive bound result.
    #[must_use]
    pub fn carry(&self, previous: &SyntaxUnitReceipt) -> Option<FileDigest> {
        if !previous.fingerprint.all_positive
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
        let now = (*self.fingerprint.get_or_init(|| Some(previous.fingerprint)))?;
        (now == previous.fingerprint).then_some(now.digest)
    }

    /// Reopens a previously hashed unit in the same immutable publication and applicability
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
    pub fn verify(&self, expected: FileDigest) -> Option<VerifiedSyntaxUnit<'_, 'graph>> {
        (self.fingerprint()? == expected).then_some(VerifiedSyntaxUnit(self))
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

fn field(sum: &mut Sha256, bytes: &[u8]) -> Option<()> {
    sum.update(u64::try_from(bytes.len()).ok()?.to_le_bytes());
    sum.update(bytes);
    Some(())
}
