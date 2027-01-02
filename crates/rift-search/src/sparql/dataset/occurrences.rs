//! Relations of candidate-bound occurrence records.

use std::collections::BTreeSet;

use rift_error::RiftError;
use rift_protocol::identity::SourceAddress;
use rift_protocol::occurrence::{OccurrenceCandidate, StoredOccurrence};
use rift_protocol::read::{Edge, Extensions, SourceUnitSpan};

use super::{GraphDatasetBuilder, SymbolRelation};
use crate::sparql::EdgeReification;

impl GraphDatasetBuilder {
    /// Writes `relation` from the owner of `record` to its target, with the reifier data
    /// `selection` requests, under the candidates the record binds its two ends to. A record
    /// without an owner establishes no relation.
    ///
    /// # Errors
    /// Refuses an invalid identity or a fact that needs more triples or literal bytes than fit.
    pub fn insert_occurrence(
        &mut self,
        record: &StoredOccurrence,
        relation: SymbolRelation,
        selection: EdgeReification,
    ) -> Result<(), RiftError> {
        let Some(edge) = occurrence_edge(record) else {
            return Ok(());
        };
        let contribution = record.target.source.as_ref().and_then(span);
        self.insert_under(occurrence_candidates(record), |graph| {
            graph.insert_reified_edge(
                &edge,
                relation,
                selection,
                (contribution.as_ref(), record.target.revision.as_ref()),
            )
        })
    }

    /// Writes the original edge row of `record` under the candidates it binds its two ends
    /// to. A record without an owner has no row.
    ///
    /// # Errors
    /// Refuses a row that fails its RDF projection.
    pub fn insert_occurrence_row(&mut self, record: &StoredOccurrence) -> Result<(), RiftError> {
        let Some(edge) = occurrence_edge(record) else {
            return Ok(());
        };
        self.insert_under(occurrence_candidates(record), |graph| {
            graph.insert_edge(&edge)
        })
    }
}

/// The candidates `record` binds its owner and target to.
#[must_use]
pub fn occurrence_candidates(record: &StoredOccurrence) -> BTreeSet<OccurrenceCandidate> {
    // An ECMAScript file module is its own member. It owns sites even when another
    // file declares the address, without competing with that declaration for uses.
    let owner = record
        .owner
        .iter()
        .map(|owner| &owner.candidate)
        .filter(|candidate| {
            candidate.member != candidate.owner.as_str()
                || !rift_protocol::language::ShippedLanguage::of(&candidate.owner.language())
                    .is_some_and(rift_protocol::language::ShippedLanguage::is_ecmascript)
        })
        .cloned();
    owner.chain([record.target.candidate.clone()]).collect()
}

/// The edge `record` establishes from its owner to its target; `None` without an owner.
#[must_use]
pub fn occurrence_edge(record: &StoredOccurrence) -> Option<Edge> {
    Some(Edge {
        from: record.owner.as_ref()?.candidate.owner.clone(),
        kind: record.kind.clone(),
        kinds: record.kinds.clone(),
        to: record.target.candidate.owner.clone(),
        occurrence: span(&record.source),
        target_source: None,
        target_revision: record.target.revision.clone(),
        providers: BTreeSet::from([record.provider]),
        derivation: record.derivation,
        confidence: record.confidence,
        producer: record.producer.clone(),
        extensions: Extensions::default(),
    })
}

/// The source unit and byte range selected by `source`.
fn span(source: &SourceAddress) -> Option<SourceUnitSpan> {
    Some(SourceUnitSpan {
        unit: source.without_range(),
        range: source.range()?.clone(),
    })
}

#[cfg(test)]
mod tests;
