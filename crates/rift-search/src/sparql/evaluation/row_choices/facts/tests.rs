use std::collections::{BTreeMap, BTreeSet};

use oxrdf::{NamedNode, Term, Variable};
use rift_error::RiftError;
use rift_protocol::occurrence::OccurrenceCandidate;
use rift_protocol::read::SymbolAddress;
use rift_protocol::symbol_read::SymbolBinding;
use spareval::{CancellationToken, QueryEvaluationError};
use spargebra::term::TriplePattern;

use super::{ChosenFacts, Matched};
use crate::sparql::resolution::SharedCandidates;
use crate::sparql::{GraphDataset, GraphFact, GraphLimits, GraphQuery, SymbolRelation};

/// One shared address whose candidate number `n` calls `callee{n}`, and all but the last one
/// call `common` too.
fn callers(candidates: usize, limits: GraphLimits) -> Result<GraphDataset, RiftError> {
    let owner = SymbolAddress::parse("rift://symbol/typescript/demo/file#shared")?;
    let mut graph = GraphDataset::builder(limits);
    for number in 0..candidates {
        let candidate = OccurrenceCandidate {
            owner: owner.clone(),
            binding: SymbolBinding::new(BTreeMap::new()).expect("no resolver facts"),
            provider: "syntax".to_owned(),
            member: number.to_string(),
        };
        let mut callees = vec![format!("rift://symbol/typescript/demo/file#callee{number}")];
        if number + 1 < candidates {
            callees.push("rift://symbol/typescript/demo/file#common".to_owned());
        }
        for callee in callees {
            let target = SymbolAddress::parse(&callee)?;
            graph.insert_under(BTreeSet::from([candidate.clone()]), |graph| {
                graph.insert(GraphFact::Relation {
                    source: &owner,
                    relation: SymbolRelation::Calls,
                    target: &target,
                })
            })?;
        }
    }
    Ok(graph.build())
}

/// The number of choices that let the shared address call each of `callees`, or the addresses
/// that need too many.
fn choices(
    dataset: &GraphDataset,
    callees: &[&str],
) -> Result<Result<usize, Vec<String>>, RiftError> {
    let query = GraphQuery::parse("SELECT ?s ?t { ?s :calls ?t }", dataset.limits())?;
    let shared = SharedCandidates::of(dataset.choices(), |_| true);
    let facts = ChosenFacts::of(dataset, &query, &shared, &CancellationToken::new())
        .expect("not cancelled")
        .expect("plain facts");
    let calls = facts.predicates.iter().next().expect("one predicate");
    let mut variables = vec![Variable::new_unchecked("s")];
    let mut values: Vec<Term> =
        vec![NamedNode::new_unchecked("rift://symbol/typescript/demo/file#shared").into()];
    let mut patterns = Vec::new();
    for callee in callees {
        let variable = Variable::new_unchecked((*callee).to_owned());
        patterns.push(TriplePattern {
            subject: variables[0].clone().into(),
            predicate: calls.clone().into(),
            object: variable.clone().into(),
        });
        variables.push(variable);
        let address = format!("rift://symbol/typescript/demo/file#{callee}");
        values.push(NamedNode::new_unchecked(address).into());
    }
    let patterns = Matched::all(&patterns, &variables);
    let found = facts.choices(&patterns, |position| values.get(position));
    Ok(found
        .map(|found| found.len())
        .ok_or_else(|| facts.crossed.get().cloned().unwrap_or_default()))
}

/// Facts of one candidate stand together, facts of two candidates of one address don't, and a
/// fact that no candidate states needs no choice.
#[test]
fn a_match_needs_the_candidates_that_state_its_facts() -> Result<(), RiftError> {
    let dataset = callers(3, GraphLimits::default())?;
    let cases: [(&[&str], usize); 6] = [
        (&["callee0"], 1),
        (&["common"], 2),
        (&["common", "callee1"], 1),
        (&["common", "callee2"], 0),
        (&["callee0", "callee1"], 0),
        (&["elsewhere"], 1),
    ];
    for (callees, expected) in cases {
        assert_eq!(choices(&dataset, callees)?, Ok(expected), "{callees:?}");
    }
    Ok(())
}

/// A match that more candidates allow than one read evaluates names their address.
#[test]
fn a_match_past_the_bound_names_its_address() -> Result<(), RiftError> {
    let limits = GraphLimits::default().with_resolutions_max(8);
    assert_eq!(choices(&callers(9, limits)?, &["common"])?, Ok(8));
    let addresses = vec!["rift://symbol/typescript/demo/file#shared".to_owned()];
    assert_eq!(choices(&callers(10, limits)?, &["common"])?, Err(addresses));
    Ok(())
}

/// The list ends as soon as the deadline or the caller cancels the read.
#[test]
fn a_cancelled_read_ends_the_list_of_facts() -> Result<(), RiftError> {
    let dataset = callers(3, GraphLimits::default())?;
    let query = GraphQuery::parse("SELECT ?s ?t { ?s :calls ?t }", dataset.limits())?;
    let shared = SharedCandidates::of(dataset.choices(), |_| true);
    let token = CancellationToken::new();
    token.cancel();
    let facts = ChosenFacts::of(&dataset, &query, &shared, &token);
    assert!(matches!(facts, Err(QueryEvaluationError::Cancelled)));
    Ok(())
}
