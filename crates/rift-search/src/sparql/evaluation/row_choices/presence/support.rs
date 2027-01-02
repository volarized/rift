//! Candidate constraints for joins and absence, bounded without keeping right-side rows.
use super::super::super::{Checkpoint, Failure};
use super::super::aggregate::{
    counter::{Support, support_bytes},
    range::addresses,
};
use super::super::facts::{Choice, ChosenFacts};
use std::collections::BTreeSet;

pub(super) fn every() -> Support {
    BTreeSet::from([Choice::new()])
}

fn bounded(
    mut held: Support,
    facts: &ChosenFacts,
    checkpoint: &Checkpoint<'_>,
) -> Result<Support, Failure> {
    let redundant = held
        .iter()
        .filter(|choice| {
            held.iter().any(|other| {
                other.len() < choice.len()
                    && other
                        .iter()
                        .all(|(place, value)| choice.get(place) == Some(value))
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    for choice in redundant {
        held.remove(&choice);
    }
    if held.len() > facts.choices_max {
        let places = held
            .iter()
            .flat_map(|choice| choice.keys().copied())
            .collect();
        return Err(Failure::Choices(addresses(facts, &places)));
    }
    checkpoint.scratch(support_bytes(&held))?;
    Ok(held)
}

pub(super) fn meet(
    left: &Support,
    right: &Support,
    facts: &ChosenFacts,
    checkpoint: &Checkpoint<'_>,
) -> Result<Support, Failure> {
    let mut held = Support::new();
    for a in left {
        for b in right {
            if b.iter()
                .any(|(place, value)| a.get(place).is_some_and(|held| held != value))
            {
                continue;
            }
            let mut both = a.clone();
            both.extend(b);
            held.insert(both);
            if held.len() > facts.choices_max {
                held = bounded(held, facts, checkpoint)?;
            }
        }
    }
    bounded(held, facts, checkpoint)
}

pub(super) fn union(
    left: Support,
    right: Support,
    facts: &ChosenFacts,
    checkpoint: &Checkpoint<'_>,
) -> Result<Support, Failure> {
    bounded(left.into_iter().chain(right).collect(), facts, checkpoint)
}

pub(super) fn subtract<'a>(
    domain: &Support,
    witnesses: impl IntoIterator<Item = &'a Choice>,
    facts: &ChosenFacts,
    checkpoint: &Checkpoint<'_>,
) -> Result<Support, Failure> {
    let mut remaining = domain.clone();
    for witness in witnesses {
        checkpoint.observe()?;
        let mut next = Support::new();
        for choice in &remaining {
            if witness
                .iter()
                .any(|(place, value)| choice.get(place).is_some_and(|held| held != value))
            {
                next.insert(choice.clone());
                continue;
            }
            let mut prefix = choice.clone();
            for (place, selected) in witness {
                if prefix.contains_key(place) {
                    continue;
                }
                for candidate in 0..facts.candidates[*place].len() {
                    if candidate != *selected {
                        let mut outside = prefix.clone();
                        outside.insert(*place, candidate);
                        next.insert(outside);
                        if next.len() > facts.choices_max {
                            next = bounded(next, facts, checkpoint)?;
                        }
                    }
                }
                prefix.insert(*place, *selected);
            }
        }
        remaining = bounded(next, facts, checkpoint)?;
        if remaining.is_empty() {
            break;
        }
    }
    Ok(remaining)
}
