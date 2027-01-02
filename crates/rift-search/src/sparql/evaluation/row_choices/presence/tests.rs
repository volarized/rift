use super::super::super::Checkpoint;
use super::super::tests::{functions, names, outcome, solutions, symbol};
use super::{Failure, SharedCandidates};
use crate::sparql::{
    GraphAnswer, GraphDataset, GraphQuery, expression::ExpressionBudget, query_thread,
};
use rift_error::{RiftError, errors};
use spareval::{CancellationToken, QueryEvaluator};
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
    let result = query_thread::run(None, || {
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
    match result {
        Ok(Some(answer)) => Ok(answer),
        Ok(None) => panic!("covered form: {text}"),
        Err(Failure::Evaluation(error)) => panic!("{text}: {error}"),
        Err(Failure::Selection) => panic!("candidate graphs disagree"),
        Err(Failure::Choices(addresses)) => panic!("{text}: {addresses:?}"),
    }
}

#[test]
fn exists_and_ask_match_whole_resolutions() -> Result<(), RiftError> {
    let small = functions(3, 64)?;
    for text in [
        "SELECT ?s { ?s :kind ?k FILTER EXISTS { ?s :kind ?k } } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k FILTER NOT EXISTS { ?s :kind 'function' } } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k FILTER EXISTS {} } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k FILTER NOT EXISTS {} } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k FILTER(EXISTS { ?s :kind ?k } || (1 / 0)) } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k FILTER(!((1 / 0) && NOT EXISTS {})) } ORDER BY ?s",
        "ASK { ?s :kind ?k }",
        "ASK { ?s :kind 'function' }",
        "ASK { ?s :kind ?k FILTER EXISTS { ?s :kind ?k } }",
    ] {
        assert_eq!(
            fallback(&small, text)?,
            outcome(&small, text)?.expect("whole resolutions agree"),
            "{text}"
        );
    }
    let large = functions(7, 64)?;
    assert_eq!(
        outcome(&large, "ASK { ?s :kind ?k }")?,
        Ok(GraphAnswer::Boolean(true))
    );
    assert_eq!(
        outcome(&large, "ASK { ?s :kind 'function' }")?,
        Ok(GraphAnswer::Boolean(false))
    );
    let text = "SELECT ?s { ?s :kind ?k FILTER EXISTS { ?s :kind ?k } } ORDER BY ?s";
    assert_eq!(
        names(&solutions(&large, text)?),
        (0..7).map(|n| vec![format!("f{n}/d")]).collect::<Vec<_>>()
    );
    assert!(
        solutions(&large, "SELECT ?s { ?s :kind ?k FILTER NOT EXISTS {} }")?
            .rows
            .is_empty()
    );
    let unbound =
        "SELECT ?s ?missing { ?s :kind ?k FILTER EXISTS { FILTER(!BOUND(?missing)) } } ORDER BY ?s";
    let table = solutions(&large, unbound)?;
    assert_eq!(table.rows.len(), 7);
    assert!(table.rows.iter().all(|row| row[1].is_none()));
    Ok(())
}

#[test]
fn exists_sees_bindings_used_only_in_its_filter() -> Result<(), RiftError> {
    let by_row = functions(7, 64)?;
    let whole = functions(7, 128)?;
    for test in ["BOUND(?s)", "!BOUND(?s)"] {
        let text =
            format!("SELECT ?s {{ ?s :kind ?k FILTER EXISTS {{ FILTER({test}) }} }} ORDER BY ?s");
        let table = solutions(&by_row, &text)?;
        assert_eq!(table, solutions(&whole, &text)?);
        assert_eq!(table.rows.len(), if test == "BOUND(?s)" { 7 } else { 0 });
    }
    Ok(())
}

#[test]
fn conditional_presence_refuses_with_the_symbols_that_decide_it() -> Result<(), RiftError> {
    let large = functions(7, 64)?;
    for text in [
        "ASK { ?s :kind 'variable' }",
        "SELECT ?s { ?s :kind ?k FILTER EXISTS { ?s :kind 'variable' } }",
    ] {
        let error = outcome(&large, text).expect_err("presence changes under candidate choices");
        assert_eq!(error.slug(), errors::search::query_evaluation_failed::SLUG);
        assert!(error.to_string().contains(symbol("f0/d").as_str()));
    }
    Ok(())
}

#[test]
fn optional_and_minus_match_whole_resolutions() -> Result<(), RiftError> {
    let small = functions(3, 64)?;
    for text in [
        "SELECT ?s { ?s :kind ?k OPTIONAL { ?s :references ?t } } ORDER BY ?s",
        "SELECT ?s ?missing { ?s :kind ?k OPTIONAL { ?s :kind 'function'; :name ?missing } } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k OPTIONAL {} } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k OPTIONAL { FILTER(!BOUND(?s)) } } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k MINUS {} } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k MINUS { ?other :kind 'variable' } } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k MINUS { ?s :kind 'function' } } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k MINUS { ?s :kind ?k } } ORDER BY ?s",
        "SELECT ?s { ?s :kind ?k OPTIONAL { ?s :kind ?other OPTIONAL {} } } ORDER BY ?s",
    ] {
        assert_eq!(
            fallback(&small, text)?,
            outcome(&small, text)?.expect("whole resolutions agree"),
            "{text}"
        );
    }
    let large = functions(7, 64)?;
    for tail in [
        "OPTIONAL {}",
        "MINUS {}",
        "MINUS { ?other :kind 'variable' }",
    ] {
        let text = format!("SELECT ?s {{ ?s :kind ?k {tail} }} ORDER BY ?s");
        assert_eq!(solutions(&large, &text)?.rows.len(), 7);
    }
    let unbound = "SELECT ?s ?missing { ?s :kind ?k OPTIONAL { ?s :kind 'function'; :name ?missing } } ORDER BY ?s";
    let table = solutions(&large, unbound)?;
    assert_eq!(table.rows.len(), 7);
    assert!(table.rows.iter().all(|row| row[1].is_none()));
    assert!(
        solutions(&large, "SELECT ?s { ?s :kind ?k MINUS { ?s :kind ?k } }")?
            .rows
            .is_empty()
    );
    Ok(())
}

#[test]
fn unbound_optional_inputs_keep_compatibility_and_duplicates() -> Result<(), RiftError> {
    let dataset = functions(7, 64)?;
    let text = "SELECT ?s { VALUES ?s { UNDEF UNDEF } OPTIONAL { ?s :kind ?k } } ORDER BY ?s";
    assert_eq!(solutions(&dataset, text)?.rows.len(), 14);
    let text = "SELECT ?s { ?s :kind ?k OPTIONAL { VALUES ?k { UNDEF UNDEF } } } ORDER BY ?s";
    assert_eq!(solutions(&dataset, text)?.rows.len(), 14);
    assert_eq!(
        fallback(&functions(3, 64)?, text)?,
        outcome(&functions(3, 64)?, text)?.expect("whole resolutions agree")
    );
    Ok(())
}

#[test]
fn optional_filters_use_the_joined_mapping() -> Result<(), RiftError> {
    let small = functions(3, 64)?;
    let text =
        "SELECT ?s ?z { ?s :kind ?k OPTIONAL { BIND(1 AS ?z) FILTER(!BOUND(?s)) } } ORDER BY ?s";
    assert_eq!(
        fallback(&small, text)?,
        outcome(&small, text)?.expect("whole resolutions agree")
    );
    let table = solutions(&functions(7, 64)?, text)?;
    assert_eq!(table.rows.len(), 7);
    assert!(table.rows.iter().all(|row| row[1].is_none()));
    Ok(())
}

#[test]
fn repeated_absence_probes_share_the_scratch_budget() -> Result<(), RiftError> {
    use super::super::tests::candidate;
    use crate::sparql::{GraphFact, GraphLimits};
    use rift_protocol::read::Language;
    let language = Language {
        name: "typescript".to_owned(),
        dialect: None,
    };
    let text = "ASK { ?s :kind ?k FILTER NOT EXISTS { ?s :kind ?k } }";
    for bytes in [64, 1024 * 1024] {
        let mut graph = GraphDataset::builder(
            GraphLimits::builder()
                .computed_bytes_max(bytes)
                .resolutions_max(64)
                .build()?,
        );
        for n in 0..100 {
            let address = symbol(&format!("f{n}"));
            if n < 7 {
                for kind in ["variable", "property"] {
                    graph.insert_under(
                        std::collections::BTreeSet::from([candidate(&address, kind)]),
                        |graph| {
                            graph.insert(GraphFact::Symbol {
                                symbol: &address,
                                kind,
                                language: &language,
                            })
                        },
                    )?;
                }
            } else {
                graph.insert(GraphFact::Symbol {
                    symbol: &address,
                    kind: "function",
                    language: &language,
                })?;
            }
        }
        let result = outcome(&graph.build(), text);
        if bytes == 64 {
            assert_eq!(
                result.expect_err("scratch must fit").slug(),
                errors::search::query_answer_limit::SLUG
            );
        } else {
            assert_eq!(result?, Ok(GraphAnswer::Boolean(false)));
        }
    }
    Ok(())
}
