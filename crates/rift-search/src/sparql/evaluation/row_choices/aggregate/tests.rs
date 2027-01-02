use super::super::super::Checkpoint;
use super::super::tests::{candidate, functions, names, outcome, solutions, symbol};
use super::{Failure, SharedCandidates};
use crate::sparql::{
    GraphAnswer, GraphDataset, GraphFact, GraphLimits, GraphQuery, QueryCancellation,
    SymbolRelation, expression::ExpressionBudget, query_thread,
};
use rift_error::{RiftError, errors};
use rift_protocol::read::Language;
use spareval::{CancellationToken, QueryEvaluator};
use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;

fn fallback(dataset: &GraphDataset, text: &str) -> Result<GraphAnswer, RiftError> {
    let query = GraphQuery::parse(text, dataset.limits())?;
    let token = CancellationToken::new();
    let expired = AtomicBool::new(false);
    let budget = ExpressionBudget::new(dataset.limits(), token.clone());
    let checkpoint = Checkpoint {
        budget: &budget,
        deadline: dataset.limits().evaluation_deadline().map(|(end, _)| end),
        expired: &expired,
    };
    let evaluator = budget.bound(
        QueryEvaluator::new().with_cancellation_token(token.clone()),
        query.separators(),
    );
    let shared = SharedCandidates::of(dataset.choices(), |_| true);
    let answer = query_thread::run(None, || {
        let query = query.for_evaluation()?;
        Ok::<_, RiftError>(super::answer(
            dataset,
            &query,
            &shared,
            &evaluator,
            &token,
            &checkpoint,
        ))
    })??;
    match answer {
        Ok(Some(answer)) => Ok(answer),
        Ok(None) => panic!("COUNT form must be covered: {text}"),
        Err(Failure::Evaluation(error)) => panic!("{text}: {error}"),
        Err(Failure::Selection) => panic!("candidate graphs disagree"),
        Err(Failure::Choices(addresses)) => panic!("{text}: {addresses:?}"),
    }
}

/// These expected cardinalities follow from one row per address and two repeated VALUES rows.
#[test]
fn counts_match_whole_resolutions_and_handwritten_numbers() -> Result<(), RiftError> {
    let small = functions(3, 64)?;
    let large = functions(7, 64)?;
    for (tail, expected) in [
        ("(COUNT(*) AS ?n) { ?s :kind ?k }", "7"),
        ("(COUNT(?s) AS ?n) { ?s :kind ?k }", "7"),
        ("(COUNT(DISTINCT ?s) AS ?n) { ?s :kind ?k }", "7"),
        ("(COUNT(DISTINCT *) AS ?n) { ?s :kind ?k }", "7"),
        ("(COUNT(?missing) AS ?n) { ?s :kind ?k }", "0"),
        ("(COUNT(*) AS ?n) { ?s :kind 'function' }", "0"),
        (
            "(COUNT(?s) AS ?n) { ?s :kind ?k VALUES ?k { 'variable' 'variable' 'property' 'property' } }",
            "14",
        ),
        (
            "(COUNT(DISTINCT ?s) AS ?n) { ?s :kind ?k VALUES ?k { 'variable' 'variable' 'property' 'property' } }",
            "7",
        ),
    ] {
        let text = format!("SELECT {tail}");
        assert_eq!(
            fallback(&small, &text)?,
            outcome(&small, &text)?.expect("whole resolutions agree")
        );
        assert_eq!(names(&solutions(&large, &text)?), [[expected]]);
    }
    Ok(())
}

#[test]
fn grouped_counts_keep_distinct_having_order_and_slice() -> Result<(), RiftError> {
    let dataset = functions(3, 64)?;
    for text in [
        "SELECT ?s (COUNT(*) AS ?n) { ?s :kind ?k } GROUP BY ?s ORDER BY ?s",
        "SELECT ?s (COUNT(DISTINCT ?k) AS ?n) { ?s :kind ?k } GROUP BY ?s HAVING(COUNT(*) > 0) ORDER BY ?s LIMIT 2 OFFSET 1",
        "SELECT DISTINCT (COUNT(*) AS ?n) { ?s :kind ?k } GROUP BY ?s",
        "SELECT ?s (COUNT(*) AS ?n) { ?s :kind 'function' } GROUP BY ?s",
    ] {
        assert_eq!(
            fallback(&dataset, text)?,
            outcome(&dataset, text)?.expect("whole resolutions agree"),
            "{text}"
        );
    }
    let large = functions(7, 64)?;
    let text = "SELECT ?s (COUNT(*) AS ?n) { ?s :kind ?k } GROUP BY ?s ORDER BY DESC(?n) LIMIT 3";
    let table = solutions(&large, text)?;
    assert_eq!(names(&table), [["f0/d", "1"], ["f1/d", "1"], ["f2/d", "1"]]);
    assert_eq!(table, solutions(&large, text)?);
    let empty = "SELECT ?s (COUNT(*) AS ?n) { ?s :kind 'function' } GROUP BY ?s";
    assert!(solutions(&large, empty)?.rows.is_empty());
    Ok(())
}

/// Seven function declarations, g, and a constant/property pair at each d address.
fn project(limits: GraphLimits) -> Result<GraphDataset, RiftError> {
    let mut graph = GraphDataset::builder(limits);
    let language = Language {
        name: "typescript".to_owned(),
        dialect: None,
    };
    let g = symbol("g");
    graph.insert(GraphFact::Symbol {
        symbol: &g,
        kind: "function",
        language: &language,
    })?;
    for number in 0..7 {
        let function = symbol(&format!("f{number}"));
        let d = symbol(&format!("f{number}/d"));
        graph.insert(GraphFact::Symbol {
            symbol: &function,
            kind: "function",
            language: &language,
        })?;
        for (kind, from) in [("variable", &function), ("property", &d)] {
            graph.insert_under(BTreeSet::from([candidate(&d, kind)]), |graph| {
                graph.insert(GraphFact::Symbol {
                    symbol: &d,
                    kind,
                    language: &language,
                })?;
                graph.insert(GraphFact::Relation {
                    source: from,
                    relation: SymbolRelation::References,
                    target: &g,
                })?;
                graph.insert(GraphFact::Relation {
                    source: &function,
                    relation: SymbolRelation::References,
                    target: &d,
                })
            })?;
        }
    }
    Ok(graph.build())
}

#[test]
fn the_issue_counts_answer_with_seven_independent_addresses() -> Result<(), RiftError> {
    let dataset = project(GraphLimits::default())?;
    let functions = "SELECT (COUNT(?s) AS ?n) { ?s :kind 'function' }";
    assert_eq!(names(&solutions(&dataset, functions)?), [["8"]]);
    let references =
        "SELECT ?b (COUNT(?a) AS ?n) { ?a :references ?b } GROUP BY ?b ORDER BY DESC(?n) LIMIT 10";
    let table = solutions(&dataset, references)?;
    let mut expected = vec![vec!["g".to_owned(), "7".to_owned()]];
    expected.extend((0..7).map(|number| vec![format!("f{number}/d"), "1".to_owned()]));
    assert_eq!(names(&table), expected);
    assert_eq!(
        names(&solutions(
            &dataset,
            "SELECT (COUNT(*) AS ?n) { ?a :references ?b }"
        )?),
        [["14"]]
    );
    Ok(())
}

#[test]
fn a_variable_count_names_the_candidate_addresses() -> Result<(), RiftError> {
    let dataset = functions(7, 64)?;
    for (text, slug) in [
        (
            "SELECT (COUNT(?s) AS ?n) { ?s :kind 'variable' }",
            errors::search::query_evaluation_failed::SLUG,
        ),
        (
            "SELECT ?k (COUNT(*) AS ?n) { ?s :kind ?k } GROUP BY ?k",
            errors::search::query_evaluation_failed::SLUG,
        ),
        (
            "SELECT (COUNT(DISTINCT ?k) AS ?n) { ?s :kind ?k }",
            errors::search::query_combination_limit::SLUG,
        ),
    ] {
        let error =
            outcome(&dataset, text).expect_err("candidate definitions give different counts");
        assert_eq!(error.slug(), slug);
        assert!(error.to_string().contains(symbol("f0/d").as_str()));
    }
    Ok(())
}

#[test]
fn retained_counters_and_constraints_observe_the_existing_byte_bound() -> Result<(), RiftError> {
    let limits = GraphLimits::builder().computed_bytes_max(64).build()?;
    let dataset = project(limits)?;
    let text = "SELECT (COUNT(?s) AS ?n) { ?s :kind ?kind }";
    let error =
        outcome(&dataset, text).expect_err("retained candidate constraints exceed 64 bytes");
    assert_eq!(error.slug(), errors::search::query_answer_limit::SLUG);
    let cancelled = QueryCancellation::new();
    cancelled.cancel();
    let dataset = project(GraphLimits::default())?;
    let query = GraphQuery::parse(text, dataset.limits())?;
    let error = dataset
        .evaluate(&query, &cancelled)
        .expect_err("cancelled COUNT");
    assert_eq!(error.slug(), errors::search::query_cancelled::SLUG);
    Ok(())
}

#[test]
fn a_shared_distinct_fact_counts_once() -> Result<(), RiftError> {
    let small = functions(3, 64)?;
    let large = functions(7, 64)?;
    let text = "SELECT (COUNT(DISTINCT ?x) AS ?n) { { VALUES ?x { 'shared' } } UNION { ?s :kind ?k BIND('shared' AS ?x) } }";
    assert_eq!(
        fallback(&small, text)?,
        outcome(&small, text)?.expect("whole resolutions agree")
    );
    assert_eq!(names(&solutions(&large, text)?), [["1"]]);
    Ok(())
}

#[test]
fn optional_rows_and_distinct_alternatives_count_once() -> Result<(), RiftError> {
    let small = functions(3, 64)?;
    let large = functions(7, 64)?;
    for (text, expected) in [
        (
            "SELECT (COUNT(*) AS ?n) { ?s :kind ?k OPTIONAL { ?s :references ?t } }",
            "7",
        ),
        (
            "SELECT (COUNT(DISTINCT ?n) AS ?count) { ?s :name ?n; :kind ?k }",
            "1",
        ),
        (
            "SELECT (COUNT(?s) AS ?n) { ?s :kind ?k FILTER EXISTS { ?s :kind ?k } }",
            "7",
        ),
    ] {
        assert_eq!(
            fallback(&small, text)?,
            outcome(&small, text)?.expect("same count")
        );
        assert_eq!(names(&solutions(&large, text)?), [[expected]]);
    }
    let varies = "SELECT (COUNT(?t) AS ?n) { ?s :kind ?k OPTIONAL { ?s :references ?t } }";
    assert!(outcome(&small, varies)?.is_err());
    assert!(outcome(&large, varies).is_err());
    Ok(())
}

#[test]
fn having_removes_a_group_before_counts_are_compared() -> Result<(), RiftError> {
    let dataset = functions(7, 64)?;
    let query = "SELECT (COUNT(*) AS ?n) { ?s :kind 'variable' } HAVING(COUNT(*) > 7)";
    assert!(solutions(&dataset, query)?.rows.is_empty());
    let pass = "SELECT (COUNT(*) AS ?n) { ?s :kind ?k OPTIONAL { ?s :name ?t; :kind 'variable' } } HAVING(COUNT(?t) >= 0)";
    assert_eq!(names(&solutions(&dataset, pass)?), [["7"]]);
    let boundary = query.replace("> 7", ">= 7");
    assert_eq!(
        outcome(&dataset, &boundary)
            .expect_err("only some counts pass")
            .slug(),
        errors::search::query_evaluation_failed::SLUG
    );
    Ok(())
}
