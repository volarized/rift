use std::collections::{BTreeMap, BTreeSet};

use rift_error::RiftError;
use rift_protocol::identity::{SourceAddress, SymbolAddress};
use rift_protocol::occurrence::{
    OccurrenceCandidate, OccurrenceOwner, OccurrenceTarget, StoredOccurrence,
};
use rift_protocol::read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind};
use rift_protocol::symbol_read::{SymbolBinding, SymbolUnavailableReason};

use crate::sparql::{
    GraphAnswer, GraphDataset, GraphLimits, GraphQuery, GraphTerm, QueryCancellation,
    SymbolRelation,
};

/// The terms of one row and the modules it holds under.
type Observed = (Vec<String>, Vec<String>);

const RUN: (&str, &str) = ("app#Main/run", "src/app/Main.java");
const PARSE: (&str, &str) = ("util#Parser/parse", "src/util/Parser.java");
const DECODE: (&str, &str) = ("codec#decode", "src/codec/Codec.java");
const ENCODE: (&str, &str) = ("codec#encode", "src/codec/Codec.java");

fn iri(name: &str) -> String {
    format!("rift://symbol/java/com/acme/{name}")
}

fn source(path: &str, start: u64) -> SourceAddress {
    let end = start + 8;
    SourceAddress::parse(&format!(
        "rift://source?namespace=local&project=app&worktree=main&path={path}#{start}-{end}"
    ))
    .expect("source address")
}

/// The candidate of `name` that `module` compiles.
fn candidate(name: &str, module: &str) -> OccurrenceCandidate {
    let facts = BTreeMap::from([("module".to_owned(), module.to_owned())]);
    OccurrenceCandidate {
        owner: SymbolAddress::parse(&iri(name)).expect("symbol"),
        binding: SymbolBinding::new(facts).expect("resolver facts"),
        provider: "syntax".to_owned(),
        member: format!("{module}:{name}"),
    }
}

/// A call at byte `start` of the owner's file, from one candidate to another declared at
/// byte `declared` of its file.
fn call(
    (from, module): ((&str, &str), &str),
    start: u64,
    (to, target_module, declared): ((&str, &str), &str, u64),
) -> StoredOccurrence {
    let address = |name: &str| {
        SymbolAddress::parse(&format!("rift://symbol/java/com/acme/{name}")).expect("address")
    };
    let owner = candidate(from.0, module);
    StoredOccurrence {
        source: source(from.1, start),
        key: format!("call:{start}"),
        owner: Some(OccurrenceOwner {
            symbol: address(from.0),
            provider: owner.provider.clone(),
            member: owner.member.clone(),
            source: source(from.1, 0),
            candidate: owner,
        }),
        target: OccurrenceTarget {
            revision: None,
            candidate: candidate(to.0, target_module),
            symbol: address(to.0),
            source: Some(source(to.1, declared)),
            scope: None,
        },
        kind: ExactKind("calls".to_owned()),
        kinds: vec![EdgeKind::Calls],
        provider: EdgeProvider::Static,
        provider_revision: 1,
        producer: None,
        derivation: EdgeDerivation::Resolution,
        confidence: None,
    }
}

fn dataset(
    text: &str,
    records: &[StoredOccurrence],
) -> Result<(GraphDataset, GraphQuery), RiftError> {
    let limits = GraphLimits::default();
    let query = GraphQuery::parse(text, &limits)?;
    let mut graph = GraphDataset::builder(limits);
    for record in records {
        graph.insert_occurrence(record, SymbolRelation::Calls, query.edge_reification())?;
    }
    Ok((graph.build(), query))
}

/// Each row's terms, with the modules of the candidates it holds under.
fn rows(text: &str, records: &[StoredOccurrence]) -> Result<Vec<Observed>, RiftError> {
    let (dataset, query) = dataset(text, records)?;
    let Ok(GraphAnswer::Solutions(table)) = dataset.evaluate(&query, &QueryCancellation::new())?
    else {
        panic!("a SELECT must answer solutions: {text}");
    };
    let text = |term: &Option<GraphTerm>| match term {
        Some(GraphTerm::Iri(iri)) => iri.clone(),
        Some(GraphTerm::Literal { value, .. }) => value.clone(),
        other => panic!("a bound term: {other:?}"),
    };
    let modules = |position: usize| {
        let held = table.candidates.get(&position).into_iter().flatten();
        let modules = held.map(|candidate| candidate.binding.facts()["module"].clone());
        modules.collect::<BTreeSet<_>>().into_iter().collect()
    };
    let rendered = table
        .rows
        .iter()
        .enumerate()
        .map(|(position, row)| (row.iter().map(text).collect(), modules(position)));
    Ok(rendered.collect())
}

/// `run` calls a `parse` that two modules compile; the reader's calls `decode`, the
/// writer's `encode`.
fn two_modules() -> [StoredOccurrence; 4] {
    [
        call((RUN, "app"), 10, (PARSE, "reader", 100)),
        call((RUN, "app"), 10, (PARSE, "writer", 200)),
        call((PARSE, "reader"), 120, (DECODE, "codec", 300)),
        call((PARSE, "writer"), 220, (ENCODE, "codec", 400)),
    ]
}

#[test]
fn test_records_of_sole_candidates_share_the_default_graph() -> Result<(), RiftError> {
    let records = [
        call((RUN, "app"), 10, (PARSE, "reader", 100)),
        call((PARSE, "reader"), 120, (DECODE, "codec", 300)),
    ];
    let text = format!(
        "SELECT ?callee {{ <{}> :calls/:calls ?callee }}",
        iri(RUN.0)
    );
    assert!(dataset(&text, &records)?.0.choices().is_empty());
    assert_eq!(rows(&text, &records)?, [(vec![iri(DECODE.0)], vec![])]);
    Ok(())
}

#[test]
fn test_path_through_two_target_candidates_keeps_each_module() -> Result<(), RiftError> {
    let text = format!(
        "SELECT ?callee {{ <{}> :calls/:calls ?callee }} ORDER BY ?callee",
        iri(RUN.0)
    );
    assert_eq!(
        rows(&text, &two_modules())?,
        [
            (vec![iri(DECODE.0)], vec!["reader".to_owned()]),
            (vec![iri(ENCODE.0)], vec!["writer".to_owned()]),
        ]
    );
    Ok(())
}

#[test]
fn test_target_contribution_follows_its_candidate() -> Result<(), RiftError> {
    let text = format!(
        "SELECT ?start {{ <{}> :calls ?method {{| :targetContribution [ :start ?start ] |}} }} \
         ORDER BY ?start",
        iri(RUN.0)
    );
    assert_eq!(
        rows(&text, &two_modules())?,
        [
            (vec!["100".to_owned()], vec!["reader".to_owned()]),
            (vec!["200".to_owned()], vec!["writer".to_owned()]),
        ]
    );
    Ok(())
}

#[test]
fn test_exact_answer_over_two_target_candidates_is_refused() -> Result<(), RiftError> {
    let text = format!(
        "ASK {{ <{}> :calls/:calls <{}> }}",
        iri(RUN.0),
        iri(DECODE.0)
    );
    let (dataset, query) = dataset(&text, &two_modules())?;
    assert_eq!(
        dataset.evaluate(&query, &QueryCancellation::new())?,
        Err(SymbolUnavailableReason::Selection)
    );
    Ok(())
}

/// Nothing is known of a package's function but its name: neither its source nor its release.
#[test]
fn a_call_of_a_package_has_its_place_and_evidence() -> Result<(), RiftError> {
    let mut record = call((RUN, "app"), 10, (PARSE, "reader", 100));
    record.target.source = None;
    let answer = rows(
        "SELECT ?start ?derivation { ?use rdf:reifies <<( ?caller :calls ?target )>>; \
         :occurrence [ :start ?start ]; :derivation ?derivation }",
        &[record],
    )?;
    assert_eq!(
        answer
            .into_iter()
            .map(|(values, _)| values)
            .collect::<Vec<_>>(),
        [vec!["10".to_owned(), "resolution".to_owned()]]
    );
    Ok(())
}

#[test]
fn a_release_target_keeps_its_revision_in_the_edge_row() -> Result<(), RiftError> {
    let mut record = call((RUN, "app"), 10, (PARSE, "reader", 100));
    let revision = rift_protocol::revision::Revision::parse("pkg:maven/org.example:parser@1.2.3")?;
    record.target.revision = Some(revision.clone());
    let edge = super::occurrence_edge(&record).expect("owned call");
    assert_eq!(edge.target_revision, Some(revision.clone()));
    let answer = rows(
        "SELECT ?revision { ?caller :calls ?target {| :targetRevision ?revision |} }",
        &[record],
    )?;
    assert_eq!(
        answer
            .into_iter()
            .map(|(values, _)| values)
            .collect::<Vec<_>>(),
        [vec!["pkg:maven/org.example:parser@1.2.3".to_owned()]]
    );
    Ok(())
}
