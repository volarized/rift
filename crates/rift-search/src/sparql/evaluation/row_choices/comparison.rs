//! The evaluation for each row against the one of whole resolutions, for the test queries.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;

use rift_error::RiftError;
use rift_protocol::occurrence::OccurrenceCandidate;
use spareval::{CancellationToken, QueryEvaluator};

use super::super::{Checkpoint, Failure, GraphAnswer, GraphTerm, SolutionTable};
use crate::sparql::dataset::GraphDataset;
use crate::sparql::expression::ExpressionBudget;
use crate::sparql::query::GraphQuery;
use crate::sparql::query_thread;
use crate::sparql::resolution::SharedCandidates;

/// The values of one row, and the candidates it holds under.
type HeldRow<'a> = (
    &'a [Option<GraphTerm>],
    Option<&'a BTreeSet<OccurrenceCandidate>>,
);

/// How often each row stands in `table`, with the candidates it holds under.
fn tally(table: &SolutionTable) -> BTreeMap<HeldRow<'_>, usize> {
    let mut counts = BTreeMap::new();
    for (position, row) in table.rows.iter().enumerate() {
        let held = table.candidates.get(&position);
        *counts.entry((row.as_slice(), held)).or_default() += 1;
    }
    counts
}

/// Asserts that the evaluation for each row gives the rows of `answer`, as often and with the
/// same candidates, and as many of them when a slice leaves open which ones. Returns whether it
/// covers the query.
///
/// # Errors
/// Returns query thread and evaluation failures, including the row plan's own limits.
pub(in crate::sparql) fn matches_by_row(
    dataset: &GraphDataset,
    query: &GraphQuery,
    answer: &GraphAnswer,
) -> Result<bool, RiftError> {
    let GraphAnswer::Solutions(expected) = answer else {
        return Ok(false);
    };
    let token = CancellationToken::new();
    let expired = AtomicBool::new(false);
    let budget = ExpressionBudget::new(dataset.limits(), token.clone());
    let checkpoint = Checkpoint {
        budget: &budget,
        deadline: dataset.limits().evaluation_deadline().map(|(end, _)| end),
        expired: &expired,
    };
    let evaluator = QueryEvaluator::new().with_cancellation_token(token.clone());
    let evaluator = budget.bound(evaluator, query.separators());
    let shared = SharedCandidates::of(dataset.choices(), |_| true);
    let (table, sliced) = query_thread::run(None, || {
        let query = query.for_evaluation()?;
        let (_, offset, limit) = query.unsliced();
        let table = super::answer(dataset, &query, &shared, &evaluator, &token, &checkpoint);
        Ok::<_, RiftError>((table, offset > 0 || limit.is_some()))
    })??;
    let table = match table {
        Ok(Some(table)) => table,
        Ok(None) => return Ok(false),
        Err(Failure::Selection) => panic!("candidate graphs disagree"),
        Err(Failure::Choices(addresses)) => panic!("too many choices at {addresses:?}"),
        Err(Failure::Evaluation(error)) => {
            return Err(super::super::evaluation_failure(
                error,
                &budget,
                &expired,
                dataset.limits(),
            ));
        }
    };
    assert_eq!(table.variables, expected.variables);
    assert_eq!(table.rows.len(), expected.rows.len());
    if !sliced {
        assert_eq!(tally(&table), tally(expected));
    }
    Ok(true)
}
