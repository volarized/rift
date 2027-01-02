//! Only addresses in the answer need witnesses. Only addresses on the
//! returned page become available to incoming edge reads.

use super::edges::retained::{QuerySources, QueryTargets, RetainedTargets};
use super::{QueryAnswer, QueryOutput, QueryReadResult};
use rift_protocol::query::RdfTerm;
use rift_protocol::read::SymbolAddress;
use std::collections::BTreeSet;

pub(super) fn select(
    sources: QuerySources,
    answer: &QueryAnswer,
    cancellation: &super::QueryCancellation,
) -> Result<QueryTargets, super::RiftError> {
    if sources.is_empty() {
        return Ok(QueryTargets::default());
    }
    sources.select(&addresses(answer), cancellation)
}

fn addresses(answer: &QueryAnswer) -> BTreeSet<SymbolAddress> {
    let mut found = BTreeSet::new();
    let mut visit = |term: &RdfTerm| {
        let mut pending = vec![term];
        while let Some(term) = pending.pop() {
            match term {
                RdfTerm::Iri { value } => {
                    if let Ok(address) = SymbolAddress::parse(value) {
                        found.insert(address);
                    }
                }
                RdfTerm::Triple { value } => {
                    pending.extend([&value.subject, &value.predicate, &value.object]);
                }
                _ => {}
            }
        }
    };
    match answer {
        QueryAnswer::Bindings { bindings, .. } => {
            for term in bindings.iter().flat_map(|row| row.values()) {
                visit(term);
            }
        }
        QueryAnswer::Graph { triples } => {
            for triple in triples {
                visit(&triple.subject);
                visit(&triple.predicate);
                visit(&triple.object);
            }
        }
        QueryAnswer::Boolean { .. } => {}
    }
    found
}

pub(super) fn publish(
    output: &QueryOutput,
    targets: &QueryTargets,
    active: Option<&RetainedTargets>,
) {
    if targets.is_empty() {
        return;
    }
    if let QueryReadResult::Results(answer) = &output.result {
        let printed = addresses(&answer.answer)
            .into_iter()
            .map(|address| (address, None))
            .collect::<Vec<_>>();
        targets.printed(&printed, active);
    }
}
