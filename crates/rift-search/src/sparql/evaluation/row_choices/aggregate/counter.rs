//! Counters retain candidate constraints and distinct keys, never input solutions.

use super::super::super::GraphTerm;
use super::super::{count::Counted, facts::Choice};
use super::{Checkpoint, Failure, invalid};
use oxrdf::Term;
use std::collections::{BTreeMap, BTreeSet};

pub(in crate::sparql::evaluation::row_choices) type Support = BTreeSet<Choice>;
pub(in crate::sparql::evaluation::row_choices) type Counts = BTreeMap<Support, usize>;

pub(in crate::sparql::evaluation::row_choices) enum Counter {
    All(Counts),
    Distinct(BTreeMap<Vec<Option<GraphTerm>>, Support>),
}

impl Counter {
    pub(in crate::sparql::evaluation::row_choices) fn new(distinct: bool) -> Self {
        if distinct {
            Self::Distinct(BTreeMap::new())
        } else {
            Self::All(BTreeMap::new())
        }
    }

    pub(in crate::sparql::evaluation::row_choices) fn add(
        &mut self,
        support: &Support,
        key: &[Option<Term>],
        checkpoint: &Checkpoint<'_>,
    ) -> Result<(), Failure> {
        match self {
            Self::All(counts) => increment(counts, support, checkpoint),
            Self::Distinct(values) => {
                let size = key_bytes(key);
                let key = ordered_key(key);
                if !values.contains_key(&key) {
                    checkpoint.retain(2048 + size)?;
                }
                let held = values.entry(key).or_default();
                for choice in support {
                    if !held.contains(choice) {
                        checkpoint.retain(2048 + choice.len().saturating_mul(128))?;
                        held.insert(choice.clone());
                    }
                }
                Ok(())
            }
        }
    }

    pub(in crate::sparql::evaluation::row_choices) fn counted(self) -> Vec<Counted> {
        match self {
            Self::All(counts) => counts.into_iter().collect(),
            Self::Distinct(values) => values.into_values().map(|support| (support, 1)).collect(),
        }
    }
}

pub(in crate::sparql::evaluation::row_choices) fn increment(
    counts: &mut Counts,
    support: &Support,
    checkpoint: &Checkpoint<'_>,
) -> Result<(), Failure> {
    if let Some(count) = counts.get_mut(support) {
        *count = count
            .checked_add(1)
            .ok_or_else(|| invalid("SPARQL count exceeds integer range"))?;
    } else {
        checkpoint.retain(2048 + support_bytes(support))?;
        counts.insert(support.clone(), 1);
    }
    Ok(())
}

pub(in crate::sparql::evaluation::row_choices) fn support_bytes(support: &Support) -> usize {
    support.iter().fold(0usize, |bytes, choice| {
        bytes.saturating_add(2048 + choice.len().saturating_mul(128))
    })
}

pub(in crate::sparql::evaluation::row_choices) fn key_bytes(key: &[Option<Term>]) -> usize {
    key.iter().flatten().fold(
        key.len().saturating_mul(
            std::mem::size_of::<Option<Term>>().max(std::mem::size_of::<Option<GraphTerm>>()),
        ),
        |bytes, term| bytes.saturating_add(super::super::super::term_bytes(term.as_ref())),
    )
}

/// Graph keys retain RDF identity; revision IRIs stay IRIs rather than answer spellings.
pub(in crate::sparql::evaluation::row_choices) fn ordered_key(
    values: &[Option<Term>],
) -> Vec<Option<GraphTerm>> {
    values
        .iter()
        .map(|value| {
            value.as_ref().map(|term| match term {
                Term::NamedNode(iri) => GraphTerm::Iri(iri.as_str().to_owned()),
                term => GraphTerm::from(term),
            })
        })
        .collect()
}
