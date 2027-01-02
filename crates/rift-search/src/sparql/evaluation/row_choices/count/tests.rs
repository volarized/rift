use std::collections::BTreeSet;

use super::{Choice, Counted, most_together};

const PLACES: usize = 4;
const CANDIDATES: usize = 3;

fn most(solutions: Vec<Counted>, choices_max: usize) -> Result<usize, Vec<usize>> {
    let Ok(most) = most_together(solutions, choices_max, &|| Ok(())) else {
        panic!("nothing stops the count");
    };
    most
}

/// The count under every choice of one candidate per place.
fn most_by_every_choice(solutions: &[Counted]) -> usize {
    let mut every = vec![Choice::new()];
    for place in 0..PLACES {
        let next = every.iter().flat_map(|held| {
            (0..CANDIDATES).map(move |kept| {
                let mut next = held.clone();
                next.insert(place, kept);
                next
            })
        });
        every = next.collect();
    }
    let count = |every: &Choice| -> usize {
        let holds = |choice: &Choice| choice.iter().all(|(place, kept)| every[place] == *kept);
        let held = solutions
            .iter()
            .filter(|(choices, _)| choices.iter().any(holds));
        held.map(|(_, count)| count).sum()
    };
    every.iter().map(count).max().unwrap_or_default()
}

/// Solutions with one or two choices of up to two places each, from the digits of `seed`.
fn solutions(mut seed: usize) -> Vec<Counted> {
    let mut digit = |bound: usize| {
        seed = (seed * 1_103_515_245 + 12_345) % 2_147_483_648;
        seed / 65_536 % bound
    };
    (0..8)
        .map(|_| {
            let choices = (0..=digit(2)).map(|_| {
                (0..digit(3))
                    .map(|_| (digit(PLACES), digit(CANDIDATES)))
                    .collect::<Choice>()
            });
            (choices.collect::<BTreeSet<_>>(), 1 + digit(3))
        })
        .collect()
}

#[test]
fn the_count_equals_the_best_of_every_choice() {
    for seed in 0..500 {
        let solutions = solutions(seed);
        let expected = most_by_every_choice(&solutions);
        assert_eq!(most(solutions.clone(), 81), Ok(expected), "{solutions:?}");
    }
}

/// Independent places add up without a bound; places that depend on each other share one, and
/// are named when they pass it.
#[test]
fn only_places_that_depend_on_each_other_are_bounded() {
    let needs = |needs: &[(usize, usize)]| {
        let choice = needs.iter().copied().collect::<Choice>();
        (BTreeSet::from([choice]), 1)
    };
    let pairs = (0..100).flat_map(|place| [needs(&[(place, 0)]), needs(&[(place, 1)])]);
    assert_eq!(most(pairs.collect(), 2), Ok(100));
    let hub = (1..100).flat_map(|place| {
        [
            needs(&[(0, 0), (place, 0)]),
            needs(&[(0, 0), (place, 1)]),
            needs(&[(0, 1), (place, 0)]),
        ]
    });
    let hub = hub.collect::<Vec<_>>();
    assert_eq!(most(hub.clone(), 4), Ok(99));
    assert_eq!(most(hub, 3), Err(vec![1, 0]));

    // Each place contributes at most once. Keeping candidate zero everywhere
    // attains seven. Fixing one place opens the cycle into a chain.
    let cycle = (0..7).flat_map(|place| {
        [
            needs(&[(place, 0)]),
            needs(&[(place, 1), ((place + 1) % 7, 0)]),
        ]
    });
    assert_eq!(most(cycle.collect(), 64), Ok(7));
}
