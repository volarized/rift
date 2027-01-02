use std::collections::{BTreeMap, BTreeSet};

use rift_error::{RiftError, errors};
use rift_protocol::occurrence::OccurrenceCandidate;
use rift_protocol::read::{Language, SymbolAddress};
use rift_protocol::symbol_read::{SymbolBinding, SymbolUnavailableReason};

use crate::sparql::{
    GraphAnswer, GraphDataset, GraphFact, GraphLimits, GraphQuery, GraphTerm, QueryCancellation,
    RevisionIri, SolutionTable, SymbolNode, SymbolRelation,
};

pub(super) fn symbol(name: &str) -> SymbolAddress {
    let id = format!("rift://symbol/typescript/demo/file#{name}");
    SymbolAddress::parse(&id).expect("canonical symbol address")
}

pub(super) fn candidate(owner: &SymbolAddress, member: &str) -> OccurrenceCandidate {
    OccurrenceCandidate {
        owner: owner.clone(),
        binding: SymbolBinding::new(BTreeMap::new()).expect("no resolver facts"),
        provider: "syntax".to_owned(),
        member: member.to_owned(),
    }
}

/// `count` functions, each with a constant and a property of the returned object at one address
/// `f{n}/d`. The function refers to both, the constant refers to `g`, the property to the
/// constant of the next function.
pub(super) fn functions(count: usize, resolutions_max: u64) -> Result<GraphDataset, RiftError> {
    functions_with_limits(
        count,
        GraphLimits::default().with_resolutions_max(resolutions_max),
    )
}

fn functions_with_limits(count: usize, limits: GraphLimits) -> Result<GraphDataset, RiftError> {
    let mut graph = GraphDataset::builder(limits);
    let language = Language {
        name: "typescript".to_owned(),
        dialect: None,
    };
    let release = rift_protocol::revision::Revision::parse("pkg:npm/demo@1.0.0")?;
    let revision = RevisionIri::of(&release)?;
    for number in 0..count {
        let function = symbol(&format!("f{number}"));
        let shared = symbol(&format!("f{number}/d"));
        let next = symbol(&format!("f{}/d", (number + 1) % count));
        for (kind, target) in [("variable", &symbol("g")), ("property", &next)] {
            let own = candidate(&shared, kind);
            graph.insert_under(BTreeSet::from([own.clone()]), |graph| {
                graph.insert(GraphFact::SymbolDetails {
                    address: SymbolNode::Established(&shared),
                    name: "d",
                    kind,
                    language: &language,
                    revision: &revision,
                })?;
                graph.insert(GraphFact::Relation {
                    source: &function,
                    relation: SymbolRelation::References,
                    target: &shared,
                })
            })?;
            let mut held = BTreeSet::from([own]);
            if kind == "property" {
                held.insert(candidate(&next, "variable"));
            }
            graph.insert_under(held, |graph| {
                graph.insert(GraphFact::Relation {
                    source: &shared,
                    relation: SymbolRelation::References,
                    target,
                })
            })?;
        }
    }
    Ok(graph.build())
}

type Outcome = Result<GraphAnswer, SymbolUnavailableReason>;

pub(super) fn outcome(dataset: &GraphDataset, text: &str) -> Result<Outcome, RiftError> {
    let query = GraphQuery::parse(text, dataset.limits())?;
    dataset.evaluate(&query, &QueryCancellation::new())
}

pub(super) fn solutions(dataset: &GraphDataset, text: &str) -> Result<SolutionTable, RiftError> {
    match outcome(dataset, text)? {
        Ok(GraphAnswer::Solutions(table)) => Ok(table),
        other => panic!("{text}: {other:?}"),
    }
}

/// The names behind `#` of every row.
pub(super) fn names(table: &SolutionTable) -> Vec<Vec<String>> {
    let name = |term: &Option<GraphTerm>| match term {
        Some(GraphTerm::Iri(iri)) => iri.rsplit('#').next().unwrap_or_default().to_owned(),
        Some(GraphTerm::Literal { value, .. }) => value.clone(),
        other => panic!("an IRI or a literal: {other:?}"),
    };
    let rows = table.rows.iter();
    rows.map(|row| row.iter().map(name).collect()).collect()
}

/// Every edge of a project with more shared addresses than one read resolves together.
#[test]
fn all_references_of_many_shared_addresses_answer() -> Result<(), RiftError> {
    let dataset = functions(40, 64)?;
    let table = solutions(&dataset, "SELECT ?a ?b { ?a :references ?b }")?;
    assert_eq!(table.rows.len(), 120);
    let of_one = "SELECT ?b { ?a :name 'd'; :kind 'variable'; :references ?b }";
    assert_eq!(names(&solutions(&dataset, of_one)?), vec![["g"]; 40]);
    Ok(())
}

/// The input and a single scan fit. The join needs both distinct rows and, even
/// when projecting only the target, independent constraints for each caller pair.
#[test]
fn a_slice_still_charges_the_join_before_projection() -> Result<(), RiftError> {
    let limits = GraphLimits::builder()
        .computed_bytes_max(1024 * 1024)
        .build()?;
    let dataset = functions_with_limits(24, limits)?;
    let scan = "SELECT ?a { ?a :references ?t } LIMIT 1";
    assert_eq!(solutions(&dataset, scan)?.rows.len(), 1);
    for columns in ["?a ?b", "?t"] {
        let text = format!("SELECT {columns} {{ ?a :references ?t . ?b :references ?t }} LIMIT 1");
        let error = outcome(&dataset, &text).expect_err("the join exceeds the byte bound");
        assert_eq!(error.slug(), errors::search::query_answer_limit::SLUG);
    }
    Ok(())
}

/// Seven addresses of two candidates make 128 resolutions. The default bound answers each query
/// for each row, a bound of 128 evaluates every resolution, and both give the same rows, as
/// often, in the same order and with the same candidates.
#[test]
fn rows_equal_those_of_every_resolution() -> Result<(), RiftError> {
    let by_row = functions(7, 64)?;
    let by_resolution = functions(7, 128)?;
    for text in [
        "SELECT ?a ?b { ?a :references ?b } ORDER BY ?a ?b",
        "SELECT DISTINCT ?a { ?a :references ?b } ORDER BY ?a",
        "SELECT ?a { ?a :references ?b } ORDER BY ?a",
        "SELECT ?a { ?a :references ?b . ?b :kind ?k } ORDER BY ?a",
        "SELECT ?b { ?a :references ?b } ORDER BY ?b",
        "SELECT ?b { ?a :references ?b } ORDER BY DESC(?b) LIMIT 5 OFFSET 3",
        "SELECT ?s ?k { ?s :name 'd'; :kind ?k } ORDER BY ?s ?k",
        "SELECT ?k { ?s :kind ?k } ORDER BY ?k",
        "SELECT ?l { ?s :kind ?k; :language ?l }",
        "SELECT ?s { ?s :kind 'variable'; :kind 'property' }",
        "SELECT ?a ?c { ?a :references ?b . ?b :references ?c } ORDER BY ?a ?c",
        "SELECT ?c { ?a :references ?b . ?b :kind ?k; :references ?c } ORDER BY ?c",
        "SELECT ?a ?d { ?a :references/:references/:references ?d } ORDER BY ?a ?d",
        "SELECT ?a ?c { ?a :references ?b . ?b :references ?c FILTER(?c != ?b) } ORDER BY ?a ?c",
        "SELECT ?a ?n { ?a :references ?b . ?b :kind ?k BIND(STR(?k) AS ?n) } ORDER BY ?a ?n",
        "SELECT ?s ?k { VALUES ?k { 'property' } ?s :kind ?k } ORDER BY ?s",
        "SELECT ?x { { ?x :kind 'variable' } UNION { ?x :references ?y } } ORDER BY ?x",
        "SELECT ?p ?o { ?s :name 'd'; ?p ?o } ORDER BY ?p ?o",
    ] {
        assert_eq!(
            solutions(&by_row, text).unwrap_or_else(|error| panic!("by row for {text}: {error}")),
            solutions(&by_resolution, text)
                .unwrap_or_else(|error| panic!("by resolution for {text}: {error}")),
            "{text}"
        );
    }
    Ok(())
}

/// Candidate-dependent absence is decided per left row without a whole-project product.
#[test]
fn absence_forms_do_not_combine_independent_addresses() -> Result<(), RiftError> {
    let dataset = functions(7, 64)?;
    let text = "SELECT ?s { ?s :kind ?k OPTIONAL { ?s :references ?t } }";
    assert_eq!(solutions(&dataset, text)?.rows.len(), 7);
    let error = outcome(&dataset, "ASK { ?s :kind 'variable' }")
        .expect_err("presence depends on the definitions");
    assert!(error.to_string().contains(symbol("f0/d").as_str()));
    Ok(())
}

/// Two addresses of `candidates` candidates, each with a kind of its own. All but the last
/// candidate call `common`.
fn kinds(candidates: usize) -> Result<GraphDataset, RiftError> {
    let mut graph = GraphDataset::builder(GraphLimits::default());
    let language = Language {
        name: "typescript".to_owned(),
        dialect: None,
    };
    for shared in ["first", "second"].map(symbol) {
        for number in 0..candidates {
            let own = BTreeSet::from([candidate(&shared, &number.to_string())]);
            let callee = if number + 1 < candidates {
                "common"
            } else {
                "last"
            };
            graph.insert_under(own, |graph| {
                graph.insert(GraphFact::Symbol {
                    symbol: &shared,
                    kind: &format!("kind{number}"),
                    language: &language,
                })?;
                graph.insert(GraphFact::Relation {
                    source: &shared,
                    relation: SymbolRelation::Calls,
                    target: &symbol(callee),
                })
            })?;
        }
    }
    Ok(graph.build())
}

/// Twelve patterns on one address of 40 candidates: 40 to the power of 12 matches if only the
/// finished rows were checked, 40 after each join.
#[test]
fn patterns_on_one_address_are_checked_at_each_join() -> Result<(), RiftError> {
    let dataset = kinds(40)?;
    let patterns = (0..12)
        .map(|number| format!(":kind ?k{number}"))
        .collect::<Vec<_>>()
        .join("; ");
    let text = format!("SELECT ?s ?k0 ?k11 {{ ?s {patterns} }}");
    let table = solutions(&dataset, &text)?;
    assert_eq!(table.rows.len(), 80);
    for (position, row) in table.rows.iter().enumerate() {
        assert_eq!(row[1], row[2]);
        assert_eq!(table.candidates[&position].len(), 1);
    }
    Ok(())
}

/// Unsupported forms retain the whole-resolution refusal. Candidate discovery
/// itself is cancellable before either plan is reached.
#[test]
fn the_form_is_checked_before_the_facts_are_listed() -> Result<(), RiftError> {
    let dataset = functions(40, 64)?;
    let cancelled = QueryCancellation::new();
    cancelled.cancel();
    let evaluated = |text: &str| {
        let query = GraphQuery::parse(text, dataset.limits())?;
        dataset.evaluate(&query, &cancelled)
    };
    for text in [
        "SELECT ?a ?b { ?a :references* ?b }",
        "SELECT ?a { ?a :kind ?k { SELECT ?a { ?a :references ?b } } }",
        "SELECT ?a { ?a :kind ?k { ?a :references ?b } UNION { ?a :name ?b } }",
    ] {
        let refused =
            outcome(&dataset, text)?.expect_err("more resolutions than one read evaluates");
        let stopped = evaluated(text).expect_err("cancelled during discovery");
        assert_eq!(
            stopped.slug(),
            errors::search::query_cancelled::SLUG,
            "{text}"
        );
        assert_eq!(refused, SymbolUnavailableReason::ResultBound, "{text}");
    }
    let error = evaluated("SELECT ?a ?b { ?a :references ?b }").expect_err("a cancelled read");
    assert_eq!(error.slug(), errors::search::query_cancelled::SLUG);
    Ok(())
}

/// A match that needs more choices than one read evaluates refuses the query, with one pattern,
/// with twelve, and under a `LIMIT`, and names its own address alone.
#[test]
fn a_row_past_the_bound_names_its_addresses() -> Result<(), RiftError> {
    let dataset = kinds(100)?;
    let calls = (0..12).map(|number| format!(":calls ?c{number}"));
    let patterns = calls.collect::<Vec<_>>().join("; ");
    for text in [
        "SELECT ?s { ?s :calls ?c }".to_owned(),
        "SELECT ?s { ?s :calls ?c } LIMIT 1".to_owned(),
        format!("SELECT ?s {{ ?s {patterns} }}"),
    ] {
        let error = outcome(&dataset, &text).expect_err("a refused row");
        assert_eq!(error.slug(), errors::search::query_combination_limit::SLUG);
        let message = error.to_string();
        assert!(message.contains("64 combinations"), "{message}");
        let named = ["first", "second"].map(|name| message.contains(symbol(name).as_str()));
        assert_eq!(named.iter().filter(|named| **named).count(), 1, "{message}");
    }
    let one = "SELECT ?s { ?s :calls ?c; :kind 'kind7' } ORDER BY ?s";
    assert_eq!(names(&solutions(&dataset, one)?), [["first"], ["second"]]);
    Ok(())
}

#[test]
fn a_count_does_not_combine_independent_candidate_addresses() -> Result<(), RiftError> {
    let dataset = functions(7, 64)?;
    let text = "SELECT (COUNT(?s) AS ?n) { ?s :kind ?k }";
    assert_eq!(names(&solutions(&dataset, text)?), [["7"]]);
    Ok(())
}

#[test]
fn ask_uses_candidate_witnesses_without_a_global_product() -> Result<(), RiftError> {
    let dataset = functions(7, 64)?;
    assert_eq!(
        outcome(&dataset, "ASK { ?s :kind ?k }")?,
        Ok(GraphAnswer::Boolean(true))
    );
    Ok(())
}
