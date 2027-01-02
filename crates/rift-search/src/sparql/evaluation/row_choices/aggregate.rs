//! Exact counts from streamed positive matches, without retaining their input table.

use super::super::{Checkpoint, Failure, GraphAnswer};
use super::{
    facts::{ChosenFacts, EveryCandidate},
    presence::run::{Row, Run},
};
use crate::sparql::{dataset::GraphDataset, query::GraphQuery, resolution::SharedCandidates};
use counter::{Counter, Counts, increment, key_bytes, ordered_key};
use oxrdf::{Literal, Term};
use plan::Plan;
use spareval::{CancellationToken, QueryEvaluationError, QueryEvaluator, QueryResults};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(super) mod counter;
mod plan;
pub(super) mod range;

pub(super) fn invalid(detail: &str) -> Failure {
    Failure::Evaluation(QueryEvaluationError::Unexpected(Box::new(
        std::io::Error::other(detail.to_owned()),
    )))
}

/// The counters and constraints of a group; an ungrouped count starts with one empty group.
struct Group {
    key: Vec<Option<Term>>,
    presence: Counts,
    counts: Vec<Counter>,
}

impl Group {
    fn new(plan: &Plan, key: Vec<Option<Term>>) -> Self {
        Self {
            key,
            presence: BTreeMap::new(),
            counts: plan
                .counts
                .iter()
                .map(|count| Counter::new(count.distinct))
                .collect(),
        }
    }

    fn meet(&mut self, plan: &Plan, row: &Row, checkpoint: &Checkpoint<'_>) -> Result<(), Failure> {
        let support = &row.support;
        if !plan.groups.is_empty() {
            increment(&mut self.presence, support, checkpoint)?;
        }
        for (spec, counter) in plan.counts.iter().zip(&mut self.counts) {
            let key = match &spec.expression {
                Some(expression) => {
                    let Some(term) = row.data.get(expression).cloned() else {
                        continue;
                    };
                    if spec.distinct {
                        vec![Some(term)]
                    } else {
                        Vec::new()
                    }
                }
                None if spec.distinct => plan
                    .columns
                    .iter()
                    .map(|variable| row.data.get(variable).cloned())
                    .collect(),
                None => Vec::new(),
            };
            counter.add(support, &key, checkpoint)?;
        }
        Ok(())
    }

    fn finish(self, plan: &Plan, runner: &Run<'_>) -> Result<Option<Vec<Option<Term>>>, Failure> {
        let checkpoint = runner.checkpoint;
        let facts = &runner.facts;
        let mut key = self.key;
        let bounds = self
            .counts
            .into_iter()
            .map(|counter| range::bounds(counter.counted(), facts, checkpoint))
            .collect::<Result<Vec<_>, _>>()?;
        let passes = having(plan, &key, &bounds, runner)?;
        if passes == Some(false) {
            return Ok(None);
        }
        if !plan.groups.is_empty() {
            let presence = range::bounds(self.presence.into_iter().collect(), facts, checkpoint)?;
            if presence.least == 0 {
                return Err(range::disagreement(facts, &presence));
            }
        }
        for (variable, count) in plan.results.iter().zip(bounds) {
            if count.least != count.most && !(passes == Some(true) && plan.hidden(variable)) {
                return Err(range::disagreement(facts, &count));
            }
            let number = u64::try_from(count.least)
                .map_err(|_| invalid("SPARQL count exceeds integer range"))?;
            key.push(Some(Literal::from(number).into()));
        }
        checkpoint.retain(2048 + key_bytes(&key))?;
        Ok(Some(key))
    }
}

/// Evaluate the filter on a superset of the possible count tuples. Only
/// unanimous outcomes are proofs, even when two counts are correlated.
fn having(
    plan: &Plan,
    key: &[Option<Term>],
    bounds: &[range::Bounds],
    runner: &Run<'_>,
) -> Result<Option<bool>, Failure> {
    let Some(expr) = &plan.having else {
        return Ok(None);
    };
    if excluded(expr, plan, bounds) {
        return Ok(Some(false));
    }
    if bounds.iter().all(|count| count.least == count.most) {
        return Ok(None);
    }
    let Some(size) = bounds.iter().try_fold(1usize, |size, count| {
        size.checked_mul((count.most - count.least).checked_add(1)?)
            .filter(|n| *n <= runner.facts.choices_max)
    }) else {
        return Ok(None);
    };
    let mut values = plan
        .groups
        .iter()
        .cloned()
        .zip(key.iter().cloned())
        .filter_map(|(name, value)| Some((name, value?)))
        .collect::<BTreeMap<_, _>>();
    let mut passes = None;
    for mut ordinal in 0..size {
        runner.checkpoint.observe()?;
        for (variable, count) in plan.results.iter().zip(bounds) {
            let width = count.most - count.least + 1;
            let number = u64::try_from(count.least + ordinal % width)
                .map_err(|_| invalid("SPARQL count exceeds integer range"))?;
            ordinal /= width;
            values.insert(variable.clone(), Literal::from(number).into());
        }
        let pass = runner.scalar(expr, &values)? == Some(true);
        if passes.is_some_and(|previous| previous != pass) {
            return Ok(None);
        }
        passes = Some(pass);
    }
    Ok(passes)
}

/// Prove a HAVING condition false over the entire range. Overlapping ranges
/// never establish agreement. The evaluator still applies the original filter.
fn excluded(expr: &spargebra::algebra::Expression, plan: &Plan, bounds: &[range::Bounds]) -> bool {
    use spargebra::{algebra::Expression, vocab::sparql};
    let (op, args) = match expr {
        Expression::And(a, b) => return excluded(a, plan, bounds) || excluded(b, plan, bounds),
        Expression::Or(a, b) => return excluded(a, plan, bounds) && excluded(b, plan, bounds),
        Expression::FunctionCall(op, args) => (op, args),
        _ => return false,
    };
    let interval = |value: &Expression| match value {
        Expression::Variable(variable) => {
            let index = plan.results.iter().position(|v| v == variable)?;
            let count = &bounds[index];
            Some((
                i128::try_from(count.least).ok()?,
                i128::try_from(count.most).ok()?,
            ))
        }
        Expression::Literal(value) if *value.datatype() == oxrdf::vocab::xsd::INTEGER => {
            let n = value.value().parse::<i128>().ok()?;
            Some((n, n))
        }
        _ => None,
    };
    let [a, b] = args.as_slice() else {
        return false;
    };
    let (Some((lo, hi)), Some((min, max))) = (interval(a), interval(b)) else {
        return false;
    };
    (*op == sparql::GREATER_THAN && hi <= min)
        || (*op == sparql::GREATER_THAN_OR_EQUAL && hi < min)
        || (*op == sparql::LESS_THAN && lo >= max)
        || (*op == sparql::LESS_THAN_OR_EQUAL && lo > max)
        || (*op == sparql::EQUALS && (hi < min || max < lo))
        || (*op == sparql::NOT_EQUALS && lo == hi && hi == min && min == max)
}

pub(super) fn answer(
    dataset: &GraphDataset,
    query: &GraphQuery,
    shared: &SharedCandidates<'_>,
    evaluator: &QueryEvaluator,
    token: &CancellationToken,
    checkpoint: &Checkpoint<'_>,
) -> Result<Option<GraphAnswer>, Failure> {
    if !query.is_exact()
        || !plan::has_group(query)
        || shared
            .told_apart
            .values()
            .flatten()
            .any(|candidate| !candidate.binding.is_empty())
    {
        return Ok(None);
    }
    checkpoint.retain(2048 + query.query().to_string().len().saturating_mul(64))?;
    let facts = ChosenFacts::charged(dataset, query, shared, token, &|bytes| {
        checkpoint.budget.retain(bytes)
    })
    .map_err(Failure::Evaluation)?;
    let Some(facts) = facts else {
        return Ok(None);
    };
    let Some(mut plan) = Plan::of(query, &facts.predicates, checkpoint) else {
        checkpoint.observe()?;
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
    let result = collect(&plan, &runner);
    if let Some(addresses) = facts.crossed.get() {
        return Err(Failure::Choices(addresses.clone()));
    }
    let bindings = result?;
    let Some(bindings) = super::ground_rows(bindings) else {
        return Ok(None);
    };
    plan.fill(bindings);
    let every = EveryCandidate {
        facts: dataset.triples(),
        graphs: &facts.graphs,
        token,
    };
    let QueryResults::Solutions(solutions) = evaluator
        .prepare(&plan.output)
        .execute(every)
        .map_err(Failure::Evaluation)?
    else {
        return Ok(None);
    };
    super::super::collect_solutions(solutions, checkpoint)
        .map(|table| Some(GraphAnswer::Solutions(table)))
}

fn collect(plan: &Plan, runner: &Run<'_>) -> Result<Vec<Vec<Option<Term>>>, Failure> {
    let checkpoint = runner.checkpoint;
    let mut groups = BTreeMap::new();
    if plan.groups.is_empty() {
        checkpoint.retain(
            2048 + plan
                .counts
                .len()
                .saturating_mul(std::mem::size_of::<Counter>()),
        )?;
        groups.insert(Vec::new(), Group::new(plan, Vec::new()));
    }
    runner.walk(
        &plan.input,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &mut |row| {
            let key = plan
                .groups
                .iter()
                .map(|variable| row.data.get(variable).cloned())
                .collect::<Vec<_>>();
            let ordered = ordered_key(&key);
            if !groups.contains_key(&ordered) {
                checkpoint.retain(
                    2048 + key_bytes(&key).saturating_mul(2)
                        + plan
                            .counts
                            .len()
                            .saturating_mul(std::mem::size_of::<Counter>()),
                )?;
                groups.insert(ordered.clone(), Group::new(plan, key));
            }
            if let Some(group) = groups.get_mut(&ordered) {
                group.meet(plan, &row, checkpoint)?;
            }
            Ok(true)
        },
    )?;
    groups
        .into_values()
        .filter_map(|group| group.finish(plan, runner).transpose())
        .collect()
}

#[cfg(test)]
mod tests;
