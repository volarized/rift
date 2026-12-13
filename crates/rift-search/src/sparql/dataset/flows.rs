//! RDF projection of flows walked from ranked symbols and the call sites that reached each step.

use std::collections::BTreeSet;

use oxrdf::{BlankNode, Literal, NamedNode, Triple, vocab::rdf};
use rift_error::RiftError;
use rift_protocol::edge_read::QueryOccurrence;
use rift_protocol::read::{EdgeKind, EdgeProvider, SourceUnitId, SourceUnitSpan, SymbolFqdn};

use super::{GraphDatasetBuilder, GraphFact, TripleWriter, content_blank_node};
use crate::sparql::{
    RetrievalSelection, VOCABULARY_NAMESPACE, VocabularyProperty, retrieval::FLOW_CLASS,
};

/// One physical use that reached a flow step, with the portable kind it established.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FlowCallSite {
    /// Portable kind the use established.
    pub kind: EdgeKind,
    /// Physical source unit and half-open byte range of the use.
    pub unit: SourceUnitId,
    /// First byte of the use.
    pub start: u64,
    /// Byte after the use.
    pub end: u64,
    /// Analyses that established the use.
    pub providers: BTreeSet<EdgeProvider>,
}

/// One step of a flow: the candidate it stands at and the uses that reached it.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryFlowStep {
    /// Owner-qualified identity of the step's candidate.
    pub symbol: SymbolFqdn,
    /// Candidate, contribution and callable scope of the step. Flows through different
    /// candidates of one symbol stay distinct.
    pub visit: String,
    /// Uses in the previous step that reached this one. Empty on the first step.
    pub sites: Vec<FlowCallSite>,
}

/// A flow walked from ranked symbols, scored by the ranked symbols it passes.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryFlow {
    /// Steps from the ranked start to the last established step.
    pub steps: Vec<QueryFlowStep>,
    /// The strongest ranked score on the flow plus a quarter of the second distinct one.
    pub score: f64,
}

/// The flows one ranked retrieval selects, strongest first.
pub type QueryFlows = Vec<QueryFlow>;

impl GraphDatasetBuilder {
    /// Projects walked flows into their service's named graph.
    ///
    /// # Errors
    /// Refuses invalid endpoint identities or a projection past the dataset bounds.
    pub fn insert_flows(
        &mut self,
        selection: &RetrievalSelection,
        flows: &QueryFlows,
    ) -> Result<(), RiftError> {
        for flow in flows {
            let mut writer = TripleWriter::default();
            write_flow(&mut writer, flow)?;
            self.insert_triples(writer.0, (&selection.graph).into())?;
        }
        Ok(())
    }
}

fn write_flow(writer: &mut TripleWriter, flow: &QueryFlow) -> Result<(), RiftError> {
    let parts: Vec<_> = std::iter::once("flow")
        .chain(flow.steps.iter().map(|step| step.visit.as_str()))
        .collect();
    let node = content_blank_node(&parts);
    writer.0.extend([
        Triple::new(node.clone(), rdf::TYPE, term(FLOW_CLASS)),
        Triple::new(node.clone(), term("score"), Literal::from(flow.score)),
    ]);
    let mut previous = None;
    for (index, step) in (0_u64..).zip(&flow.steps) {
        let step_node = content_blank_node(&[node.as_str(), &index.to_string()]);
        let value = writer.symbol(&step.symbol)?;
        writer.0.extend([
            Triple::new(node.clone(), term("steps"), step_node.clone()),
            Triple::new(
                step_node.clone(),
                VocabularyProperty::Index.iri(),
                Literal::from(index),
            ),
            Triple::new(step_node.clone(), term("value"), value),
        ]);
        if let Some(caller) = previous {
            write_sites(writer, &step_node, caller, step)?;
        }
        previous = Some(&step.symbol);
    }
    Ok(())
}

fn write_sites(
    writer: &mut TripleWriter,
    node: &BlankNode,
    caller: &SymbolFqdn,
    step: &QueryFlowStep,
) -> Result<(), RiftError> {
    for site in &step.sites {
        for provider in &site.providers {
            writer.0.push(Triple::new(
                node.clone(),
                term("provider"),
                Literal::from(provider.as_ref()),
            ));
        }
        let key = format!(
            "{} {} {} {}",
            step.symbol.as_str(),
            site.unit.as_str(),
            site.start,
            site.end
        );
        let occurrence = QueryOccurrence {
            target_source: None,
            target_revision: None,
            target: step.symbol.clone(),
            enclosing: Some(caller.clone()),
            source: SourceUnitSpan {
                unit: site.unit.clone(),
                range: rift_protocol::read::TextRange {
                    start: site.start,
                    end: site.end,
                },
            },
            kind: site.kind,
        };
        GraphFact::Occurrence {
            key: &key,
            occurrence: &occurrence,
            source: None,
        }
        .write_triples(writer)?;
        let evidence = content_blank_node(&["occurrence", &key]);
        writer
            .0
            .push(Triple::new(node.clone(), term("evidence"), evidence));
    }
    Ok(())
}

fn term(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{VOCABULARY_NAMESPACE}{local}"))
}
