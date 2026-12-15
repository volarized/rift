//! RDF projection of acquired paths of call edges and their call sites.

use oxrdf::{BlankNode, Literal, NamedNode, Triple, vocab::rdf};
use rift_error::RiftError;
use rift_protocol::identity::SourceAddress;
use rift_protocol::occurrence::StoredOccurrence;
use rift_provider::traversal::{RankedFlow, RankedFlows};

use super::{GraphDatasetBuilder, TripleWriter, structural_blank_node};
use crate::sparql::{
    RetrievalSelection, VOCABULARY_NAMESPACE, VocabularyClass, VocabularyProperty,
    retrieval::FLOW_CLASS,
};

/// Candidate-bound ranked flow page and its original claims.
pub type QueryFlows = RankedFlows;

impl GraphDatasetBuilder {
    /// Projects complete flow records into their service's named graph.
    ///
    /// # Errors
    /// Refuses invalid endpoint identities or a projection past the dataset bounds.
    pub fn insert_flows(
        &mut self,
        selection: &RetrievalSelection,
        flows: &QueryFlows,
    ) -> Result<(), RiftError> {
        for path in &flows.paths {
            let mut writer = TripleWriter::default();
            write_path(&mut writer, path)?;
            self.insert_triples(writer.0, (&selection.graph).into())?;
        }
        Ok(())
    }
}

fn write_path(writer: &mut TripleWriter, path: &RankedFlow) -> Result<(), RiftError> {
    let identity = serde_json::to_string(
        &path
            .steps
            .iter()
            .map(|step| (&step.visit, &step.kind))
            .collect::<Vec<_>>(),
    )
    .map_err(|error| {
        rift_error::errors::server::read_task()
            .operation("flow identity")
            .detail(error.to_string())
            .error()
    })?;
    let flow = structural_blank_node(&["flow", &identity]);
    writer.0.extend([
        Triple::new(flow.clone(), rdf::TYPE, term(FLOW_CLASS)),
        Triple::new(flow.clone(), term("score"), Literal::from(path.score)),
    ]);
    for (index, selected) in (0_u64..).zip(&path.steps) {
        let step = structural_blank_node(&[flow.as_str(), &index.to_string()]);
        let value = writer.symbol(&selected.visit.candidate.owner)?;
        writer.0.extend([
            Triple::new(flow.clone(), term("steps"), step.clone()),
            Triple::new(
                step.clone(),
                VocabularyProperty::Index.iri(),
                Literal::from(index),
            ),
            Triple::new(step.clone(), term("value"), value),
        ]);
        if let Some(previous) = index
            .checked_sub(1)
            .and_then(|index| usize::try_from(index).ok())
        {
            for claim in &path.claims[previous] {
                write_site(writer, &step, claim)?;
            }
        }
    }
    Ok(())
}

fn write_site(
    writer: &mut TripleWriter,
    step: &BlankNode,
    claim: &StoredOccurrence,
) -> Result<(), RiftError> {
    writer.0.push(Triple::new(
        step.clone(),
        term("provider"),
        Literal::from(claim.provider.as_ref()),
    ));
    let key = format!(
        "{} {} {}",
        claim.target.candidate.owner, claim.source, claim.key
    );
    let site = writer.typed(
        structural_blank_node(&["occurrence", &key]),
        VocabularyClass::Occurrence,
    );
    let target = writer.symbol(&claim.target.candidate.owner)?;
    writer.link(&target, VocabularyProperty::Usages, site.clone());
    if let Some(owner) = &claim.owner {
        let owner = writer.symbol(&owner.candidate.owner)?;
        writer.link(&site, VocabularyProperty::Of, owner);
    }
    write_origin(writer, &site, &claim.source);
    writer.0.extend([
        Triple::new(step.clone(), term("evidence"), site.clone()),
        Triple::new(site, term("kind"), Literal::from(claim.kind.0.as_str())),
    ]);
    Ok(())
}

fn write_origin(writer: &mut TripleWriter, site: &BlankNode, source: &SourceAddress) {
    let unit = writer.typed(
        NamedNode::new_unchecked(source.without_range().to_string()),
        VocabularyClass::SourceUnit,
    );
    let location = if let Some(range) = source.range() {
        let location = structural_blank_node(&[site.as_str(), &source.to_string()]);
        writer.link(site, VocabularyProperty::Range, location.clone());
        writer.link(
            &location,
            VocabularyProperty::Start,
            Literal::from(range.start),
        );
        writer.link(&location, VocabularyProperty::End, Literal::from(range.end));
        location
    } else {
        site.clone()
    };
    writer.link(&location, VocabularyProperty::Unit, unit);
}

fn term(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{VOCABULARY_NAMESPACE}{local}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_origins_keep_namespaces_selectors_ranges_and_fileless_keys() {
        for address in [
            "rift://source?namespace=local&project=app&worktree=main&path=src/lib.rs#2-8",
            "rift://source?namespace=cargo&package=demo&revision=1.0&path=src/lib.rs#2-8",
            "rift://source?namespace=stdlib&runtime=python&revision=3.12&key=builtins.print",
            "rift://source?namespace=url&url=https://example.com/api",
        ] {
            let source = SourceAddress::parse(address).expect("source address");
            let site = BlankNode::new_unchecked("site");
            let mut writer = TripleWriter::default();
            write_origin(&mut writer, &site, &source);
            let unit = NamedNode::new_unchecked(source.without_range().to_string());
            assert!(writer.0.contains(&Triple::new(
                unit.clone(),
                rdf::TYPE,
                VocabularyClass::SourceUnit.iri()
            )));
            let location = if let Some(range) = source.range() {
                let location = structural_blank_node(&[site.as_str(), address]);
                assert!(writer.0.contains(&Triple::new(
                    site.clone(),
                    VocabularyProperty::Range.iri(),
                    location.clone()
                )));
                assert!(writer.0.contains(&Triple::new(
                    location.clone(),
                    VocabularyProperty::Start.iri(),
                    Literal::from(range.start)
                )));
                assert!(writer.0.contains(&Triple::new(
                    location.clone(),
                    VocabularyProperty::End.iri(),
                    Literal::from(range.end)
                )));
                location
            } else {
                site.clone()
            };
            assert!(writer.0.contains(&Triple::new(
                location,
                VocabularyProperty::Unit.iri(),
                unit
            )));
        }
    }
}
