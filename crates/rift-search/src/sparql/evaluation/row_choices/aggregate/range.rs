//! Independent candidate choices are counted apart; dependent choices remain bounded.

use super::super::{
    count::{Counted, tied},
    facts::{Choice, ChosenFacts},
};
use super::{Checkpoint, Failure, invalid};
use std::collections::{BTreeMap, BTreeSet};

pub(in crate::sparql::evaluation::row_choices) struct Bounds {
    pub(in crate::sparql::evaluation::row_choices) least: usize,
    pub(in crate::sparql::evaluation::row_choices) most: usize,
    pub(in crate::sparql::evaluation::row_choices) places: BTreeSet<usize>,
}

pub(in crate::sparql::evaluation::row_choices) fn bounds(
    mut solutions: Vec<Counted>,
    facts: &ChosenFacts,
    checkpoint: &Checkpoint<'_>,
) -> Result<Bounds, Failure> {
    let mut result = Bounds {
        least: 0,
        most: 0,
        places: BTreeSet::new(),
    };
    // Alternatives for one distinct value are a disjunction. If one
    // address alone covers every candidate, the value needs no choices.
    for (choices, _) in &mut solutions {
        checkpoint.observe()?;
        let mut seen = BTreeMap::<usize, usize>::new();
        if choices.iter().any(|choice| {
            if choice.is_empty() {
                return true;
            }
            if choice.len() != 1 {
                return false;
            }
            let Some(&place) = choice.keys().next() else {
                return false;
            };
            let count = seen.entry(place).or_default();
            *count += 1;
            *count == facts.candidates[place].len()
        }) {
            *choices = BTreeSet::from([Choice::new()]);
        }
    }
    fold_alternatives(&mut solutions, facts, checkpoint)?;
    for component in tied(solutions) {
        let _component = checkpoint.budget.scope();
        checkpoint.observe()?;
        let places = component
            .iter()
            .filter(|(choices, _)| !choices.contains(&Choice::new()))
            .flat_map(|(choices, _)| choices.iter().flat_map(BTreeMap::keys))
            .copied()
            .collect::<BTreeSet<_>>();
        let worlds = places
            .iter()
            .try_fold(1usize, |worlds, place| {
                worlds
                    .checked_mul(facts.candidates[*place].len())
                    .filter(|worlds| *worlds <= facts.choices_max)
            })
            .ok_or_else(|| Failure::Choices(addresses(facts, &places)))?;
        checkpoint.scratch(places.len().saturating_mul(256))?;
        let mut least = usize::MAX;
        let mut most = 0;
        for world in 0..worlds {
            checkpoint.observe()?;
            let mut selected = Choice::new();
            let mut position = world;
            for place in &places {
                let size = facts.candidates[*place].len();
                selected.insert(*place, position % size);
                position /= size;
            }
            let mut count = 0usize;
            for (choices, amount) in &component {
                if choices.iter().any(|choice| {
                    choice
                        .iter()
                        .all(|(place, value)| selected.get(place) == Some(value))
                }) {
                    count = count
                        .checked_add(*amount)
                        .ok_or_else(|| invalid("SPARQL count exceeds integer range"))?;
                }
            }
            least = least.min(count);
            most = most.max(count);
        }
        result.least = result
            .least
            .checked_add(least)
            .ok_or_else(|| invalid("SPARQL count exceeds integer range"))?;
        result.most = result
            .most
            .checked_add(most)
            .ok_or_else(|| invalid("SPARQL count exceeds integer range"))?;
        if least != most {
            result.places.extend(places);
        }
    }
    Ok(result)
}

/// An OPTIONAL match and its unmatched row can contribute equally. Collapse
/// terms with equal multiplicity across one address before tying addresses.
fn fold_alternatives(
    solutions: &mut Vec<Counted>,
    facts: &ChosenFacts,
    checkpoint: &Checkpoint<'_>,
) -> Result<(), Failure> {
    let mut singles = BTreeMap::<Choice, usize>::new();
    let mut pending = Vec::new();
    for (mut choices, count) in std::mem::take(solutions) {
        if choices.len() == 1
            && let Some(choice) = choices.pop_first()
        {
            pending.push((choice, count));
        } else {
            solutions.push((choices, count));
        }
    }
    while let Some((mut choice, count)) = pending.pop() {
        checkpoint.observe()?;
        let amount = singles
            .remove(&choice)
            .unwrap_or_default()
            .checked_add(count)
            .ok_or_else(|| invalid("SPARQL count exceeds integer range"))?;
        let mut folded = false;
        for place in choice.keys().copied().collect::<Vec<_>>() {
            let selected = choice[&place];
            let candidates = 0..facts.candidates[place].len();
            let complete = candidates.clone().all(|index| {
                choice.insert(place, index);
                index == selected || singles.get(&choice) == Some(&amount)
            });
            choice.insert(place, selected);
            if complete {
                for index in candidates {
                    choice.insert(place, index);
                    singles.remove(&choice);
                }
                choice.remove(&place);
                folded = true;
                break;
            }
        }
        if folded {
            pending.push((choice, amount));
        } else {
            singles.insert(choice, amount);
        }
    }
    solutions.extend(
        singles
            .into_iter()
            .map(|(choice, count)| (BTreeSet::from([choice]), count)),
    );
    Ok(())
}

pub(in crate::sparql::evaluation::row_choices) fn addresses(
    facts: &ChosenFacts,
    places: &BTreeSet<usize>,
) -> Vec<String> {
    places
        .iter()
        .filter_map(|place| facts.candidates[*place].first())
        .map(|candidate| candidate.owner.to_string())
        .collect()
}

pub(in crate::sparql::evaluation::row_choices) fn disagreement(
    facts: &ChosenFacts,
    bounds: &Bounds,
) -> Failure {
    invalid(&format!(
        "candidate definitions of {} give different answers",
        addresses(facts, &bounds.places).join(", ")
    ))
}
