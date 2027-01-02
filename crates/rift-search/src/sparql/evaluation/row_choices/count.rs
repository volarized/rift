//! How often one choice of candidates allows a row.

use std::collections::{BTreeMap, BTreeSet};

use super::super::Failure;
use super::facts::Choice;

/// How many equal solutions stand under the same choices.
pub(super) type Counted = (BTreeSet<Choice>, usize);

/// The most of `solutions` that one choice allows together. Solutions that no shared IRI ties
/// together add up. Split a tied group at the IRI that participates in the most
/// dependencies, then count the groups that become independent.
///
/// `choices_left` divides by the candidates at each such IRI, so the IRIs that depend on each
/// other are bounded and the independent ones are not. Answers the places of those that
/// depend on each other as the inner error once no choice is left.
///
/// # Errors
/// Returns the failure of `observe`, which is asked before each group is counted.
pub(super) fn most_together(
    solutions: Vec<Counted>,
    choices_left: usize,
    observe: &dyn Fn() -> Result<(), Failure>,
) -> Result<Result<usize, Vec<usize>>, Failure> {
    let mut most = 0;
    for tied in tied(solutions) {
        observe()?;
        if let [(_, count)] = tied.as_slice() {
            most += count;
            continue;
        }
        let mut needs = BTreeMap::<usize, (usize, BTreeSet<usize>)>::new();
        // Each joint choice couples a place to the other places it needs.
        // Counting only mentions can prefer the end of a chain over a place
        // that splits it, making every remaining choice depend on the first.
        for choice in tied.iter().flat_map(|(choices, _)| choices) {
            for (place, kept) in choice {
                let (needed, candidates) = needs.entry(*place).or_default();
                *needed = needed.saturating_add(choice.len());
                candidates.insert(*kept);
            }
        }
        // Where all solutions need the same candidate, none excludes another one.
        let agreed = needs.iter().filter(|(_, (_, kept))| kept.len() == 1);
        let agreed = agreed.map(|(place, _)| *place).collect::<BTreeSet<_>>();
        if !agreed.is_empty() {
            let others = tied
                .iter()
                .map(|(choices, count)| (without(choices, &agreed), *count))
                .collect();
            match most_together(others, choices_left, observe)? {
                Ok(together) => most += together,
                Err(places) => return Ok(Err(places)),
            }
            continue;
        }
        let busiest = needs.iter().max_by_key(|(_, (needed, _))| *needed);
        let Some((place, (_, candidates))) = busiest else {
            continue;
        };
        let left = choices_left / candidates.len();
        if left == 0 {
            return Ok(Err(vec![*place]));
        }
        let mut best = 0;
        for candidate in candidates {
            let allowed = tied
                .iter()
                .map(|(choices, count)| (under(choices, *place, *candidate), *count))
                .filter(|(choices, _)| !choices.is_empty())
                .collect();
            match most_together(allowed, left, observe)? {
                Ok(together) => best = best.max(together),
                Err(mut places) => {
                    places.push(*place);
                    return Ok(Err(places));
                }
            }
        }
        most += best;
    }
    Ok(Ok(most))
}

/// What `choices` still need once `candidate` is kept at `place`.
fn under(choices: &BTreeSet<Choice>, place: usize, candidate: usize) -> BTreeSet<Choice> {
    let mut left = BTreeSet::new();
    for choice in choices {
        let mut choice = choice.clone();
        if choice.remove(&place).is_none_or(|kept| kept == candidate) {
            left.insert(choice);
        }
    }
    left
}

/// `choices` without what they need at `places`.
fn without(choices: &BTreeSet<Choice>, places: &BTreeSet<usize>) -> BTreeSet<Choice> {
    let rest = choices.iter().map(|choice| {
        let mut choice = choice.clone();
        choice.retain(|place, _| !places.contains(place));
        choice
    });
    rest.collect()
}

/// Groups the solutions that a shared IRI ties together. One that every choice allows is a
/// group of its own.
pub(super) fn tied(solutions: Vec<Counted>) -> Vec<Vec<Counted>> {
    let is_free = |choices: &BTreeSet<Choice>| choices.contains(&Choice::new());
    let mut parents = BTreeMap::<usize, usize>::new();
    for (choices, _) in solutions.iter().filter(|(choices, _)| !is_free(choices)) {
        let mut places = choices.iter().flat_map(BTreeMap::keys).copied();
        let Some(first) = places.next() else {
            continue;
        };
        let first = root(&mut parents, first);
        for place in places {
            let other = root(&mut parents, place);
            parents.insert(other, first);
        }
    }
    let mut groups = Vec::new();
    let mut tied = BTreeMap::<usize, Vec<Counted>>::new();
    for solution in solutions {
        let place = solution.0.iter().find_map(|choice| choice.keys().next());
        match place.copied() {
            Some(place) if !is_free(&solution.0) => {
                let group = tied.entry(root(&mut parents, place)).or_default();
                group.push(solution);
            }
            _ => groups.push(vec![solution]),
        }
    }
    groups.extend(tied.into_values());
    groups
}

/// The place that stands for every one tied to `place`.
fn root(parents: &mut BTreeMap<usize, usize>, mut place: usize) -> usize {
    loop {
        let parent = *parents.entry(place).or_insert(place);
        if parent == place {
            return place;
        }
        let above = parents[&parent];
        parents.insert(place, above);
        place = above;
    }
}

#[cfg(test)]
mod tests;
