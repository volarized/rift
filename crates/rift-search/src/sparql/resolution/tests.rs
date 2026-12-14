use std::collections::{BTreeMap, BTreeSet};

use rift_error::RiftError;
use rift_protocol::occurrence::OccurrenceCandidate;
use rift_protocol::read::{Language, SymbolFqdn};
use rift_protocol::symbol_read::{SymbolBinding, SymbolUnavailableReason};

use super::super::{
    GraphAnswer, GraphDataset, GraphFact, GraphLimits, GraphQuery, GraphTerm, QueryCancellation,
    SymbolRelation,
};

const PARSER: &str = "rift://symbol/java/com/acme/util#Parser";
const PARSE: &str = "rift://symbol/java/com/acme/util#Parser/parse";
const READER: &str = "rift://symbol/java/com/acme/reader#Main";
const WRITER: &str = "rift://symbol/java/com/acme/writer#Main";
const DECODE: &str = "rift://symbol/java/com/acme/codec#decode";
const ENCODE: &str = "rift://symbol/java/com/acme/codec#encode";

type Outcome = Result<GraphAnswer, SymbolUnavailableReason>;
/// The IRIs of one row and the modules it holds under.
type Observed = (Vec<String>, Vec<String>);

fn symbol(id: &str) -> SymbolFqdn {
    let address = rift_protocol::identity::SymbolAddress::parse(id).expect("symbol address");
    SymbolFqdn::new(
        rift_protocol::identity::SymbolNamespace::Local,
        &address.language(),
        &address.path(),
    )
    .expect("internal fixture identity")
}

/// The candidate of `id` that `module` compiles, told apart by `member` inside one module.
fn choice(id: &str, module: &str, member: &str) -> OccurrenceCandidate {
    let facts = BTreeMap::from([("module".to_owned(), module.to_owned())]);
    OccurrenceCandidate {
        owner: symbol(id),
        binding: SymbolBinding::new(facts).expect("resolver facts"),
        provider: "syntax".to_owned(),
        member: member.to_owned(),
    }
}

/// Two modules compile one `Parser`: the reader's `parse` calls `decode`, the writer's
/// calls `encode`, and each module's `Main` references its own `Parser`.
fn modules() -> Result<GraphDataset, RiftError> {
    let mut graph = GraphDataset::builder(GraphLimits::default());
    let java = Language {
        name: "java".to_owned(),
        dialect: None,
    };
    graph.insert(GraphFact::Symbol {
        symbol: &symbol(PARSER),
        kind: "class",
        language: &java,
    })?;
    for (module, main, callee) in [("reader", READER, DECODE), ("writer", WRITER, ENCODE)] {
        let (parser, parse) = (choice(PARSER, module, "0"), choice(PARSE, module, "0"));
        let relations = [
            (vec![&parser], main, SymbolRelation::References, PARSER),
            (
                vec![&parser, &parse],
                PARSER,
                SymbolRelation::Contains,
                PARSE,
            ),
            (vec![&parse], PARSE, SymbolRelation::Calls, callee),
        ];
        for (choices, source, relation, target) in relations {
            let (source, target) = (symbol(source), symbol(target));
            graph.insert_under(choices.into_iter().cloned().collect(), |graph| {
                graph.insert(GraphFact::Relation {
                    source: &source,
                    relation,
                    target: &target,
                })
            })?;
        }
    }
    Ok(graph.build())
}

fn outcome(dataset: &GraphDataset, text: &str) -> Result<Outcome, RiftError> {
    let query = GraphQuery::parse(text, dataset.limits())?;
    dataset.evaluate(&query, &QueryCancellation::new())
}

/// The rows of a `SELECT` in answer order, with the modules each row holds under.
fn rows(dataset: &GraphDataset, text: &str) -> Result<Vec<Observed>, RiftError> {
    let Ok(GraphAnswer::Solutions(table)) = outcome(dataset, text)? else {
        panic!("a SELECT must answer solutions: {text}");
    };
    let iri = |term: Option<GraphTerm>| match term {
        Some(GraphTerm::Iri(iri)) => iri,
        other => panic!("an IRI: {other:?}"),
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
        .map(|(position, row)| (row.iter().cloned().map(iri).collect(), modules(position)));
    Ok(rendered.collect())
}

fn row(terms: &[&str], modules: &[&str]) -> Observed {
    let owned = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect();
    (owned(terms), owned(modules))
}

#[test]
fn test_join_shared_iri_keeps_one_candidate() -> Result<(), RiftError> {
    let found = rows(
        &modules()?,
        "SELECT ?main ?callee { ?main :references ?parser . ?parser :contains ?method . \
         ?method :calls ?callee } ORDER BY ?callee",
    )?;
    assert_eq!(
        found,
        [
            row(&[READER, DECODE], &["reader"]),
            row(&[WRITER, ENCODE], &["writer"])
        ]
    );
    Ok(())
}

#[test]
fn test_distinct_address_reports_both_candidates() -> Result<(), RiftError> {
    let found = rows(
        &modules()?,
        "SELECT DISTINCT ?parser { ?main :references ?parser }",
    )?;
    assert_eq!(found, [row(&[PARSER], &["reader", "writer"])]);
    Ok(())
}

#[test]
fn test_paths_walk_one_candidate_in_both_directions() -> Result<(), RiftError> {
    let dataset = modules()?;
    let forward = format!("SELECT ?callee {{ <{READER}> :references/:contains/:calls ?callee }}");
    assert_eq!(rows(&dataset, &forward)?, [row(&[DECODE], &["reader"])]);
    let reverse = format!("SELECT ?main {{ <{ENCODE}> ^:calls/^:contains/^:references ?main }}");
    assert_eq!(rows(&dataset, &reverse)?, [row(&[WRITER], &["writer"])]);
    Ok(())
}

#[test]
fn test_bind_forwards_the_candidate_through_if_and_coalesce() -> Result<(), RiftError> {
    let query = format!(
        "SELECT ?callee {{ <{READER}> :references ?parser . \
         BIND(IF(BOUND(?parser), ?parser, <{WRITER}>) AS ?chosen) \
         BIND(COALESCE(?missing, ?chosen) AS ?forwarded) \
         ?forwarded :contains ?method . ?method :calls ?callee }}"
    );
    assert_eq!(rows(&modules()?, &query)?, [row(&[DECODE], &["reader"])]);
    Ok(())
}

#[test]
fn test_outer_order_and_slice_apply_across_resolutions() -> Result<(), RiftError> {
    let dataset = modules()?;
    let ordered = "SELECT ?callee { ?method :calls ?callee } ORDER BY DESC(?callee)";
    assert_eq!(
        rows(&dataset, ordered)?,
        [row(&[ENCODE], &["writer"]), row(&[DECODE], &["reader"])]
    );
    let sliced = format!("{ordered} OFFSET 1 LIMIT 1");
    assert_eq!(rows(&dataset, &sliced)?, [row(&[DECODE], &["reader"])]);
    Ok(())
}

#[test]
fn test_exact_forms_refuse_resolutions_that_disagree() -> Result<(), RiftError> {
    let dataset = modules()?;
    for query in [
        format!("ASK {{ ?method :calls <{DECODE}> }}"),
        "SELECT ?callee (COUNT(?method) AS ?count) { ?method :calls ?callee } GROUP BY ?callee"
            .to_owned(),
        format!(
            "SELECT ?main {{ ?main :references ?parser OPTIONAL {{ ?parser :contains ?method . ?method :calls <{DECODE}> }} FILTER(!BOUND(?method)) }}"
        ),
        format!(
            "SELECT ?main {{ ?main :references ?parser MINUS {{ ?parser :contains ?method . ?method :calls <{DECODE}> }} }}"
        ),
        format!(
            "SELECT ?main {{ ?main :references ?parser FILTER NOT EXISTS {{ ?parser :contains ?method . ?method :calls <{DECODE}> }} }}"
        ),
        format!(
            "SELECT ?main {{ {{ SELECT ?parser {{ ?parser :contains ?method . ?method :calls <{DECODE}> }} LIMIT 1 }} ?main :references ?parser }}"
        ),
        format!(
            "CONSTRUCT {{ ?main :calls <{DECODE}> }} WHERE {{ ?main :references ?parser . ?parser :contains ?method . ?method :calls <{DECODE}> }}"
        ),
    ] {
        assert_eq!(
            outcome(&dataset, &query)?,
            Err(SymbolUnavailableReason::Selection),
            "{query}"
        );
    }
    Ok(())
}

#[test]
fn test_exact_forms_answer_where_resolutions_agree() -> Result<(), RiftError> {
    let dataset = modules()?;
    assert_eq!(
        outcome(&dataset, "ASK { ?parser :contains ?method }")?,
        Ok(GraphAnswer::Boolean(true))
    );
    let counted = "SELECT (COUNT(?method) AS ?count) { ?parser :contains ?method }";
    let Ok(GraphAnswer::Solutions(table)) = outcome(&dataset, counted)? else {
        panic!("an aggregate answers solutions");
    };
    assert!(
        matches!(&table.rows[..], [row] if matches!(&row[..], [Some(GraphTerm::Literal { value, .. })] if value == "1"))
    );
    // Each resolution labels the template's blank node anew.
    let described =
        "CONSTRUCT { [] :kind ?kind } WHERE { ?parser :contains ?method ; :kind ?kind }";
    let Ok(GraphAnswer::Graph(triples)) = outcome(&dataset, described)? else {
        panic!("resolutions answer one graph up to blank node renaming");
    };
    assert_eq!(triples.len(), 1);
    Ok(())
}

/// `symbols` shared IRIs, each with one candidate per member of `members` in every module.
fn shared(
    symbols: usize,
    modules: &[&str],
    members: &[&str],
    limits: GraphLimits,
) -> Result<GraphDataset, RiftError> {
    let mut graph = GraphDataset::builder(limits);
    for position in 0..symbols {
        let id = format!("{PARSER}{position}");
        for (module, member) in modules
            .iter()
            .flat_map(|module| members.iter().map(move |member| (module, member)))
        {
            graph.insert_under(BTreeSet::from([choice(&id, module, member)]), |graph| {
                graph.insert(GraphFact::Relation {
                    source: &symbol(&id),
                    relation: SymbolRelation::Calls,
                    target: &symbol(DECODE),
                })
            })?;
        }
    }
    Ok(graph.build())
}

#[test]
fn test_one_resolver_fact_gives_one_resolution_per_value() -> Result<(), RiftError> {
    let dataset = shared(40, &["reader", "writer"], &["0"], GraphLimits::default())?;
    let found = rows(
        &dataset,
        "SELECT DISTINCT ?callee { ?caller :calls ?callee }",
    )?;
    assert_eq!(found, [row(&[DECODE], &[])]);
    Ok(())
}

#[test]
fn test_resolutions_past_the_bound_refuse_the_read() -> Result<(), RiftError> {
    let text = "SELECT DISTINCT ?callee { ?caller :calls ?callee }";
    let dataset = shared(7, &["reader"], &["0", "1"], GraphLimits::default())?;
    assert_eq!(
        outcome(&dataset, text)?,
        Err(SymbolUnavailableReason::ResultBound)
    );
    let configured = GraphLimits::default().with_resolutions_max(128);
    let dataset = shared(7, &["reader"], &["0", "1"], configured)?;
    assert_eq!(rows(&dataset, text)?, [row(&[DECODE], &[])]);
    Ok(())
}

#[test]
fn candidate_metadata_of_distinct_owners_shares_one_public_iri() -> Result<(), RiftError> {
    let mut graph = GraphDataset::builder(GraphLimits::default());
    let java = Language {
        name: "java".into(),
        dialect: None,
    };
    for (owner, module, kind) in [
        ("local", "reader", "class"),
        ("local:docs", "writer", "interface"),
    ] {
        let mut candidate = choice(PARSER, module, "Parser");
        candidate.owner = SymbolFqdn::parse(&format!(
            "rift://symbol/{owner}/~/java/com/acme/util#Parser"
        ))?;
        graph.insert_under(BTreeSet::from([candidate.clone()]), |graph| {
            graph.insert(GraphFact::Symbol {
                symbol: &candidate.owner,
                kind,
                language: &java,
            })
        })?;
    }
    let graph = graph.build();
    let query = format!("SELECT ?kind {{ <{PARSER}> :kind ?kind }} ORDER BY ?kind");
    let Ok(GraphAnswer::Solutions(table)) = outcome(&graph, &query)? else {
        panic!("candidate metadata answers rows");
    };
    assert_eq!(table.rows.len(), 2);
    assert_eq!(table.candidates.len(), 2);
    for (row, module) in table.rows.iter().zip(["reader", "writer"]) {
        let position = table
            .rows
            .iter()
            .position(|selected| selected == row)
            .expect("row position");
        assert_eq!(
            table.candidates[&position]
                .iter()
                .map(|candidate| candidate.binding.facts()["module"].as_str())
                .collect::<Vec<_>>(),
            [module]
        );
    }
    let query = format!("ASK {{ <{PARSER}> :kind 'class'; :kind 'interface' }}");
    assert_eq!(outcome(&graph, &query)?, Ok(GraphAnswer::Boolean(false)));
    Ok(())
}
