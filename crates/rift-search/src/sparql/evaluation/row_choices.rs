//! One evaluation of a `SELECT` of plain patterns, with the candidates chosen for each row.
//!
//! A resolution of the whole dataset chooses a candidate for every shared IRI, so their number
//! doubles with each IRI of two candidates, although one row meets only a few of them. Here the
//! query is evaluated once over the facts of every candidate. Each join drops the matches that
//! no choice of candidates allows, and the choices that are left are counted for each row.
//!
//! A join therefore never holds more matches than some choice allows, times the matches of the
//! one pattern it adds, whatever number of patterns meet at one shared IRI.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use oxrdf::{Literal, Term, Variable};
use rift_protocol::occurrence::OccurrenceCandidate;
use spareval::{
    CancellationToken, QueryEvaluationError, QueryEvaluator, QueryResults, QuerySolutionIter,
};

use super::{Checkpoint, Failure, GraphTerm, SolutionTable};
use crate::sparql::dataset::GraphDataset;
use crate::sparql::query::GraphQuery;
use crate::sparql::resolution::SharedCandidates;
use aggregate::counter::{Counts, Support, increment, key_bytes};
use count::most_together;
use facts::{Choice, ChosenFacts, EveryCandidate, Matched};
use row_query::{JoinCheck, RowQuery, branch_variable};

mod aggregate;
mod presence;

/// VALUES has no spelling for a blank node. Refuse the plan when a result
/// would lose its RDF identity on the way to the outer solution modifiers.
fn ground_rows(
    rows: Vec<Vec<Option<Term>>>,
) -> Option<Vec<Vec<Option<spargebra::term::GroundTerm>>>> {
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| match value {
                    None => Some(None),
                    Some(Term::NamedNode(node)) => Some(Some(node.into())),
                    Some(Term::Literal(literal)) => Some(Some(literal.into())),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

pub(super) fn exact_answer(
    dataset: &GraphDataset,
    query: &GraphQuery,
    shared: &SharedCandidates<'_>,
    evaluator: &QueryEvaluator,
    token: &CancellationToken,
    checkpoint: &Checkpoint<'_>,
) -> Result<Option<super::GraphAnswer>, Failure> {
    match aggregate::answer(dataset, query, shared, evaluator, token, checkpoint)? {
        Some(answer) => Ok(Some(answer)),
        None => presence::answer(dataset, query, shared, evaluator, token, checkpoint),
    }
}

#[cfg(test)]
mod comparison;
mod count;
mod facts;
mod row_query;

#[cfg(test)]
pub(in crate::sparql) use comparison::matches_by_row;

/// Answers `query` by one evaluation over the facts `shared` reads: every row that some choice
/// of candidates allows. Returns `None` for a query this evaluation does not cover, by its form
/// or by the resolver facts of a candidate.
///
/// # Errors
/// Returns the evaluator's failure, cancellation included, and `Failure::Choices` for a row
/// or a match in a join that needs more choices than one read evaluates.
pub(super) fn answer(
    dataset: &GraphDataset,
    query: &GraphQuery,
    shared: &SharedCandidates<'_>,
    evaluator: &QueryEvaluator,
    token: &CancellationToken,
    checkpoint: &Checkpoint<'_>,
) -> Result<Option<SolutionTable>, Failure> {
    // The form alone decides whether a query is covered; a refused one reads no facts.
    if RowQuery::of(query, &HashSet::new()).is_none() {
        return Ok(None);
    }
    let facts = ChosenFacts::charged(dataset, query, shared, token, &|bytes| {
        checkpoint.budget.retain(bytes)
    })
    .map_err(Failure::Evaluation)?;
    let Some(facts) = facts else {
        return Ok(None);
    };
    let Some(rows) = RowQuery::of(query, &facts.predicates) else {
        return Ok(None);
    };
    let facts = Arc::new(facts);
    let evaluator = rows
        .checks
        .iter()
        .fold(evaluator.clone(), |evaluator, check| {
            checked(evaluator, &facts, check, token)
        });
    let every = EveryCandidate {
        facts: dataset.triples(),
        graphs: &facts.graphs,
        token,
    };
    let results = evaluator.prepare(&rows.query).execute(every);
    let answered = match results.map_err(Failure::Evaluation) {
        Ok(QueryResults::Solutions(solutions)) => {
            allowed_rows(&facts, &rows, solutions, checkpoint)
        }
        Ok(_) => return Ok(None),
        Err(failure) => Err(failure),
    };
    // A match past the bound cancels the evaluation, which then fails as cancelled.
    if let Some(addresses) = facts.crossed.get() {
        return Err(Failure::Choices(addresses.clone()));
    }
    let answered = answered?;
    checkpoint.observe()?;
    Ok(answered)
}

/// Registers `check`, which drops the matches of a join that no choice allows.
fn checked(
    evaluator: QueryEvaluator,
    facts: &Arc<ChosenFacts>,
    check: &JoinCheck,
    token: &CancellationToken,
) -> QueryEvaluator {
    let facts = Arc::clone(facts);
    let token = token.clone();
    let patterns = Matched::all(&check.patterns, &check.arguments);
    evaluator.with_custom_function(check.name.clone(), move |values| {
        let choices = facts.choices(&patterns, |position| values.get(position));
        if choices.is_none() {
            token.cancel();
        }
        choices.map(|choices| Literal::from(!choices.is_empty()).into())
    })
}

fn stopped() -> Failure {
    Failure::Evaluation(QueryEvaluationError::Cancelled)
}

/// The rows some choice allows, in the order of the solutions, each as often as the choice that
/// allows it most, within the outer slice.
fn allowed_rows(
    facts: &ChosenFacts,
    query: &RowQuery,
    solutions: QuerySolutionIter<'_>,
    checkpoint: &Checkpoint<'_>,
) -> Result<Option<SolutionTable>, Failure> {
    let columns = solutions.variables().to_vec();
    let column = |variable: &Variable| columns.iter().position(|held| held == variable);
    let projected = query.variables.iter().map(column).collect::<Vec<_>>();
    let branch = column(&branch_variable());
    let branches = query
        .branches
        .iter()
        .map(|patterns| Matched::all(patterns, &columns))
        .collect::<Vec<_>>();
    let mut order = Vec::new();
    let mut places = HashMap::<Vec<Option<Term>>, usize>::new();
    let mut rows = Vec::<AllowedRow>::new();
    for solution in solutions {
        checkpoint.observe()?;
        let solution = solution.map_err(Failure::Evaluation)?;
        let value = |position: usize| solution.values().get(position)?.as_ref();
        let number = match branch.and_then(value) {
            Some(Term::Literal(number)) => number.value().parse::<usize>().ok(),
            _ => None,
        };
        let Some(patterns) = number.and_then(|number| branches.get(number)) else {
            return Ok(None);
        };
        let choices = facts.choices(patterns, value).ok_or_else(stopped)?;
        if choices.is_empty() {
            continue;
        }
        if facts.has_resolver_facts(&choices) {
            return Ok(None);
        }
        let row = projected
            .iter()
            .map(|position| position.and_then(value).cloned())
            .collect::<Vec<_>>();
        let place = match places.entry(row) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                checkpoint.retain(2048 + key_bytes(entry.key()))?;
                rows.push(AllowedRow::new(entry.key(), facts));
                *entry.insert(rows.len() - 1)
            }
        };
        if !query.distinct || rows[place].always.is_none() {
            checkpoint.retain(std::mem::size_of::<usize>())?;
            order.push(place);
        }
        rows[place].meet(&choices, facts, query.distinct, checkpoint)?;
    }
    let mut terms = vec![Vec::new(); rows.len()];
    for (row, place) in places {
        terms[place] = row;
    }
    for row in &mut rows {
        row.left = if query.distinct {
            1
        } else {
            let solutions = std::mem::take(&mut row.solutions).into_iter().collect();
            let observe = || checkpoint.observe();
            match most_together(solutions, facts.choices_max, &observe)? {
                Ok(most) => most,
                Err(places) => {
                    facts.cross(places.iter());
                    return Err(stopped());
                }
            }
        };
    }
    sliced(facts, query, &order, rows, &terms, checkpoint).map(Some)
}

/// The rows in `order` within the outer slice, each with the candidates it holds under.
fn sliced(
    facts: &ChosenFacts,
    query: &RowQuery,
    order: &[usize],
    mut rows: Vec<AllowedRow>,
    terms: &[Vec<Option<Term>>],
    checkpoint: &Checkpoint<'_>,
) -> Result<SolutionTable, Failure> {
    let size = |value: u64| usize::try_from(value).unwrap_or(usize::MAX);
    let mut table = SolutionTable {
        variables: query
            .variables
            .iter()
            .map(|name| name.as_str().to_owned())
            .collect(),
        rows: Vec::new(),
        candidates: BTreeMap::new(),
    };
    let mut skipped = size(query.offset);
    let limit = query.limit.map_or(usize::MAX, size);
    for place in order {
        if table.rows.len() == limit {
            break;
        }
        let row = &mut rows[*place];
        if row.left == 0 {
            continue;
        }
        row.left -= 1;
        if skipped > 0 {
            skipped -= 1;
            continue;
        }
        checkpoint.retain(key_bytes(&terms[*place]))?;
        let candidates = row.candidates(&terms[*place], facts);
        if !candidates.is_empty() {
            checkpoint.retain(facts::candidate_bytes(candidates.iter().copied()))?;
            table
                .candidates
                .insert(table.rows.len(), candidates.into_iter().cloned().collect());
        }
        let values = terms[*place].iter();
        table.rows.push(
            values
                .map(|term| term.as_ref().map(GraphTerm::from))
                .collect(),
        );
    }
    Ok(table)
}

/// One distinct row, and what the choices that allow it have in common.
struct AllowedRow {
    /// How often the row is still to be given.
    left: usize,
    /// How many solutions give the row, by the choices that allow each of them.
    solutions: Counts,
    /// What every choice that allows the row keeps; `None` before the first one.
    always: Option<Choice>,
    /// The candidates the row holds under, at each shared IRI it names.
    named: BTreeMap<usize, BTreeSet<usize>>,
}

impl AllowedRow {
    fn new(row: &[Option<Term>], facts: &ChosenFacts) -> Self {
        let places = named_iris(row).filter_map(|iri| facts.places.get(iri));
        Self {
            left: 0,
            solutions: BTreeMap::new(),
            always: None,
            named: places.map(|place| (*place, BTreeSet::new())).collect(),
        }
    }

    /// Adds one solution that gives this row under each of `choices`.
    fn meet(
        &mut self,
        choices: &Support,
        facts: &ChosenFacts,
        distinct: bool,
        checkpoint: &Checkpoint<'_>,
    ) -> Result<(), Failure> {
        for choice in choices {
            match &mut self.always {
                Some(always) => always.retain(|place, kept| choice.get(place) == Some(kept)),
                always => {
                    checkpoint.retain(choice.len().saturating_mul(128))?;
                    *always = Some(choice.clone());
                }
            }
            for (place, held) in &mut self.named {
                if let Some(kept) = choice.get(place) {
                    if held.insert(*kept) {
                        checkpoint.retain(128)?;
                    }
                } else {
                    let count = facts.candidates[*place].len();
                    if held.len() < count {
                        checkpoint.retain((count - held.len()).saturating_mul(128))?;
                        held.extend(0..count);
                    }
                }
            }
        }
        if !distinct {
            increment(&mut self.solutions, choices, checkpoint)?;
        }
        Ok(())
    }

    /// The candidates the row holds under: those it is met with at the shared IRIs it names, and
    /// those that every choice allowing it keeps.
    fn candidates<'facts>(
        &self,
        row: &[Option<Term>],
        facts: &'facts ChosenFacts,
    ) -> BTreeSet<&'facts OccurrenceCandidate> {
        let named = self.named.iter();
        let named = named.flat_map(|(place, kept)| kept.iter().map(move |kept| (place, kept)));
        let mut found = named
            .chain(self.always.iter().flatten())
            .map(|(place, kept)| &facts.candidates[*place][*kept])
            .collect::<BTreeSet<_>>();
        let alike = named_iris(row).filter_map(|iri| facts.alike.get(iri));
        found.extend(alike.flatten());
        found
    }
}

/// The IRIs a row names.
fn named_iris(row: &[Option<Term>]) -> impl Iterator<Item = &str> {
    row.iter().filter_map(|term| match term {
        Some(Term::NamedNode(iri)) => Some(iri.as_str()),
        _ => None,
    })
}

#[cfg(test)]
mod tests;
