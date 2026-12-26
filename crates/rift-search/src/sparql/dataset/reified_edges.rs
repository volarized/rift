//! Reifiers for the target coordinates of physical symbol uses.

use oxrdf::{BlankNode, GraphNameRef, Literal, NamedNode, Triple, vocab::rdf};
use rift_error::RiftError;
use rift_protocol::producer::FactProducer;
use rift_protocol::read::{Edge, EdgeDerivation, EdgeProvider, SourceUnitSpan};
use rift_protocol::revision::Revision;

use super::{GraphDatasetBuilder, GraphFact, RevisionIri, SymbolRelation, TripleWriter};
use crate::sparql::{EdgeReification, VocabularyProperty as Property};

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct EdgeEvidence {
    /// The source, the property and the target of the relation.
    relation: (NamedNode, NamedNode, NamedNode),
    occurrence: Option<(String, u64, u64)>,
    target_source: Option<(String, u64, u64)>,
    target_revision: Option<Revision>,
    derivation: &'static str,
    confidence: Option<u64>,
    providers: std::collections::BTreeSet<EdgeProvider>,
    producer: Option<FactProducer>,
}

fn span_key(span: &SourceUnitSpan) -> (String, u64, u64) {
    (span.unit.to_string(), span.range.start, span.range.end)
}

impl GraphDatasetBuilder {
    /// Writes a plain relation and the reifier data the query requests for this use.
    /// Pass the exact contribution and revision the analysis establishes. Both absent
    /// writes just the relation.
    ///
    /// # Errors
    /// Refuses an invalid identity or a fact that needs more triples or literal bytes than fit.
    pub fn insert_reified_edge(
        &mut self,
        edge: &Edge,
        relation: SymbolRelation,
        selection: EdgeReification,
        (target_source, target_revision): (Option<&SourceUnitSpan>, Option<&Revision>),
    ) -> Result<(), RiftError> {
        if selection.is_empty() || (target_source.is_none() && target_revision.is_none()) {
            return self.insert(GraphFact::Relation {
                source: &edge.from,
                relation,
                target: &edge.to,
            });
        }

        let mut out = TripleWriter::default();
        let source = out.symbol(&edge.from)?;
        let target = out.symbol(&edge.to)?;
        let property = relation.property().iri();
        let relation = Triple::new(source.clone(), property.clone(), target.clone());
        out.0.push(relation.clone());

        let evidence = EdgeEvidence {
            relation: (source, property, target),
            occurrence: edge.occurrence.as_ref().map(span_key),
            target_source: target_source.map(span_key),
            target_revision: target_revision.cloned(),
            derivation: derivation_name(edge.derivation),
            confidence: edge.confidence.map(f64::to_bits),
            providers: edge.providers.clone(),
            producer: edge.producer.clone(),
        };
        let known = self.edge_reifiers.get(&evidence).copied();
        let ordinal = known.unwrap_or(self.edge_reifiers.len());
        let node = BlankNode::new_unchecked(format!("reifier{ordinal}"));
        let before = out.0.len();
        out.edge_annotations(&node, edge, selection, target_source, target_revision)?;
        let annotated = out.0.len() > before;
        if annotated {
            out.0.push(Triple::new(node, rdf::REIFIES, relation));
        }
        self.insert_triples(out.0, GraphNameRef::DefaultGraph);
        if annotated && known.is_none() {
            self.edge_reifiers.insert(evidence, ordinal);
        }
        Ok(())
    }
}

impl TripleWriter {
    fn edge_annotations(
        &mut self,
        node: &BlankNode,
        edge: &Edge,
        selection: EdgeReification,
        target_source: Option<&SourceUnitSpan>,
        target_revision: Option<&Revision>,
    ) -> Result<(), RiftError> {
        if selection.includes(Property::Occurrence)
            && let Some(span) = &edge.occurrence
        {
            self.location_with(node, Property::Occurrence, &span.unit, &span.range)?;
        }
        if selection.includes(Property::TargetContribution)
            && let Some(span) = target_source
        {
            self.location_with(node, Property::TargetContribution, &span.unit, &span.range)?;
        }
        if selection.includes(Property::TargetRevision)
            && let Some(revision) = target_revision
        {
            let revision = self.revision(&RevisionIri::of(revision)?);
            self.link(node, Property::TargetRevision, revision);
        }
        if selection.includes(Property::Derivation) {
            self.literal(node, Property::Derivation, derivation_name(edge.derivation));
        }
        if selection.includes(Property::Confidence)
            && let Some(value) = edge.confidence
        {
            self.link(node, Property::Confidence, Literal::from(value));
        }
        if selection.includes(Property::Provider) {
            for provider in &edge.providers {
                self.literal(node, Property::Provider, provider.as_ref());
            }
        }
        Ok(())
    }
}

const fn derivation_name(derivation: EdgeDerivation) -> &'static str {
    match derivation {
        EdgeDerivation::Resolution => "resolution",
        EdgeDerivation::Syntax => "syntax",
        EdgeDerivation::Heuristic => "heuristic",
    }
}
