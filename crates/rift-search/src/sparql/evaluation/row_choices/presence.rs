//! Exact presence and absence from per-left-row streams and bounded candidate constraints.
use super::super::{Checkpoint, Failure, GraphAnswer};
use super::aggregate::{
    counter::{Counter, key_bytes, ordered_key},
    range::{Bounds, disagreement},
};
use super::facts::{ChosenFacts, EveryCandidate};
use crate::sparql::{dataset::GraphDataset, query::GraphQuery, resolution::SharedCandidates};
use oxrdf::Term;
use plan::Plan;
use run::{Row, Run};
use spareval::{CancellationToken, QueryEvaluator, QueryResults};
use spargebra::Query;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

pub(super) mod plan;
pub(super) mod run;
mod support;

pub(super) fn answer(
    dataset: &GraphDataset,
    query: &GraphQuery,
    shared: &SharedCandidates<'_>,
    evaluator: &QueryEvaluator,
    token: &CancellationToken,
    checkpoint: &Checkpoint<'_>,
) -> Result<Option<GraphAnswer>, Failure> {
    if !query.is_exact() {
        return Ok(None);
    }
    let preflight = Plan::of(query, &HashSet::new(), checkpoint);
    checkpoint.observe()?;
    if preflight.is_none()
        || shared
            .told_apart
            .values()
            .flatten()
            .any(|candidate| !candidate.binding.is_empty())
    {
        return Ok(None);
    }
    drop(preflight);
    let Some(facts) = ChosenFacts::charged(dataset, query, shared, token, &|bytes| {
        checkpoint.budget.retain(bytes)
    })
    .map_err(Failure::Evaluation)?
    else {
        return Ok(None);
    };
    let planned = Plan::of(query, &facts.predicates, checkpoint);
    checkpoint.observe()?;
    let Some(mut plan) = planned else {
        return Ok(None);
    };
    let facts = Arc::new(facts);
    let runner = Run {
        dataset,
        facts: Arc::clone(&facts),
        evaluator,
        token,
        checkpoint,
        template: &plan.template,
        choice_width: shared
            .read
            .iter()
            .map(|(set, _)| set.len())
            .max()
            .unwrap_or_default(),
    };
    let result = if plan.output.is_some() {
        collect(&plan, &runner).map(Evaluated::Rows)
    } else {
        ask(&plan, &runner).map(Evaluated::Boolean)
    };
    if let Some(addresses) = facts.crossed.get() {
        return Err(Failure::Choices(addresses.clone()));
    }
    match result? {
        Evaluated::Boolean(value) => Ok(Some(GraphAnswer::Boolean(value))),
        Evaluated::Rows(bindings) => {
            let Some(bindings) = super::ground_rows(bindings) else {
                return Ok(None);
            };
            plan.fill(bindings);
            let Some(query) = &plan.output else {
                return Ok(None);
            };
            let every = EveryCandidate {
                facts: dataset.triples(),
                graphs: &facts.graphs,
                token,
            };
            match evaluator
                .prepare(query)
                .execute(every)
                .map_err(Failure::Evaluation)?
            {
                QueryResults::Solutions(rows) => super::super::collect_solutions(rows, checkpoint)
                    .map(|table| Some(GraphAnswer::Solutions(table))),
                QueryResults::Graph(rows) => {
                    let graph = super::super::collect_triples(rows, checkpoint)?;
                    if matches!(query, Query::Describe(_)) {
                        check_descriptions(&graph, &facts, checkpoint)?;
                    }
                    Ok(Some(GraphAnswer::Graph(graph)))
                }
                QueryResults::Boolean(_) => Ok(None),
            }
        }
    }
}

/// DESCRIBE reads outgoing facts after selecting subjects. A stable subject
/// alone does not prove a stable graph, even for a constant target.
fn check_descriptions(
    graph: &[oxrdf::Triple],
    facts: &ChosenFacts,
    checkpoint: &Checkpoint<'_>,
) -> Result<(), Failure> {
    for triple in graph {
        checkpoint.observe()?;
        let Some(witnesses) = facts.needs.get(triple) else {
            continue;
        };
        let _scope = checkpoint.budget.scope();
        if !support::subtract(&support::every(), witnesses, facts, checkpoint)?.is_empty() {
            return Err(Failure::Selection);
        }
    }
    Ok(())
}

enum Evaluated {
    Rows(Vec<Vec<Option<Term>>>),
    Boolean(bool),
}
struct Counted {
    values: Vec<Option<Term>>,
    counter: Counter,
}

fn collect(plan: &Plan, runner: &Run<'_>) -> Result<Vec<Vec<Option<Term>>>, Failure> {
    let graph = matches!(plan.output, Some(Query::Construct(_) | Query::Describe(_)));
    let mut counted = BTreeMap::new();
    runner.walk(
        &plan.pattern,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &mut |row: Row| {
            let values = plan
                .columns
                .iter()
                .map(|variable| row.data.get(variable).cloned())
                .collect::<Vec<_>>();
            let key = ordered_key(&values);
            if !counted.contains_key(&key) {
                runner
                    .checkpoint
                    .retain(2048 + key_bytes(&values).saturating_mul(2))?;
                counted.insert(
                    key.clone(),
                    Counted {
                        values,
                        counter: Counter::new(plan.distinct),
                    },
                );
            }
            if let Some(held) = counted.get_mut(&key) {
                held.counter.add(&row.support, &[], runner.checkpoint)?;
            }
            Ok(true)
        },
    )?;
    let mut bindings = Vec::new();
    for held in counted.into_values() {
        let _row = runner.checkpoint.budget.scope();
        let solutions = held.counter.counted();
        let count = if plan.distinct {
            let choices = solutions
                .into_iter()
                .flat_map(|(choices, _)| choices)
                .collect::<BTreeSet<_>>();
            if !support::subtract(
                &support::every(),
                &choices,
                &runner.facts,
                runner.checkpoint,
            )?
            .is_empty()
            {
                return Err(if graph {
                    Failure::Selection
                } else {
                    uncertain(&runner.facts, &choices)
                });
            }
            1
        } else {
            let bounds =
                super::aggregate::range::bounds(solutions, &runner.facts, runner.checkpoint)?;
            if bounds.least != bounds.most {
                return Err(if graph {
                    Failure::Selection
                } else {
                    disagreement(&runner.facts, &bounds)
                });
            }
            bounds.least
        };
        for _ in 0..count {
            runner
                .checkpoint
                .retain(2048 + key_bytes(&held.values).saturating_mul(2))?;
            bindings.push(held.values.clone());
        }
    }
    Ok(bindings)
}

fn ask(plan: &Plan, runner: &Run<'_>) -> Result<bool, Failure> {
    let mut remaining = support::every();
    let mut seen = false;
    runner.walk(
        &plan.pattern,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &mut |row| {
            seen = true;
            remaining =
                support::subtract(&remaining, &row.support, &runner.facts, runner.checkpoint)?;
            Ok(!remaining.is_empty())
        },
    )?;
    if !seen {
        return Ok(false);
    }
    if remaining.is_empty() {
        return Ok(true);
    }
    Err(uncertain(&runner.facts, &remaining))
}

fn uncertain(facts: &ChosenFacts, choices: &super::aggregate::counter::Support) -> Failure {
    let places = choices
        .iter()
        .flat_map(|choice| choice.keys().copied())
        .collect();
    disagreement(
        facts,
        &Bounds {
            least: 0,
            most: 1,
            places,
        },
    )
}

#[cfg(test)]
mod tests;
