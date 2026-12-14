//! Relations of candidate-bound occurrence records.

use std::collections::BTreeSet;

use rift_error::RiftError;
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};
use rift_protocol::occurrence::StoredOccurrence;
use rift_protocol::read::{Edge, Extensions, SourceUnitId, SourceUnitSpan};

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
        let Some(owner) = &record.owner else {
            return Ok(());
        };
        let target = &record.target;
        let edge = Edge {
            from: owner.candidate.owner.clone(),
            kind: record.kind.clone(),
            kinds: record.kinds.clone(),
            to: target.candidate.owner.clone(),
            occurrence: span(&record.source),
            target_source: None,
            target_revision: None,
            providers: BTreeSet::from([record.provider]),
            derivation: record.derivation,
            confidence: record.confidence,
            producer: record.producer.clone(),
            extensions: Extensions::default(),
        };
        let contribution = target.source.as_ref().and_then(span);
        let candidates = BTreeSet::from([owner.candidate.clone(), target.candidate.clone()]);
        self.insert_under(candidates, |graph| {
            graph.insert_reified_edge(&edge, relation, selection, (contribution.as_ref(), None))
        })
    }
}

/// The project unit and byte range `source` selects; `None` for an address without a range
/// or outside the project's files.
fn span(source: &SourceAddress) -> Option<SourceUnitSpan> {
    let (SourceNamespace::Local, SourceTarget::Path(path)) = (source.namespace(), source.target())
    else {
        return None;
    };
    Some(SourceUnitSpan {
        unit: SourceUnitId::project(path),
        range: source.range()?.clone(),
    })
}

#[cfg(test)]
mod tests;
