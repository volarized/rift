//! The present places of declarations that the rows of an earlier publication name.
//!
//! An edit of a function body moves the declarations behind it and changes nothing another
//! file reads. The rows of a file that names one of them then differ from the earlier ones in
//! the place of the target alone, so they are taken over with the present place in it.

use std::collections::{BTreeMap, BTreeSet};

use get_size2::{GetSize as _, GetSizeTracker};
use rift_core::{ContributionReference, DeclarationBinding, SourceUnitId, SymbolResolution};
use rift_protocol::btree_material_bytes;
use rift_protocol::identity::SymbolAddress;
use rift_provider::{NormalizedGraph, NormalizedTarget};

use super::StaticOccurrence;

/// How a graph records one declaration, and where.
type State = (SymbolResolution, Option<SymbolAddress>, DeclarationBinding);

/// What one publication records of every declaration of some files.
#[derive(Debug, Default)]
pub(super) struct States(BTreeMap<SourceUnitId, BTreeMap<ContributionReference, State>>);

impl States {
    pub(super) fn of<'unit>(
        graph: &NormalizedGraph,
        units: impl IntoIterator<Item = &'unit SourceUnitId>,
    ) -> Self {
        let states = units.into_iter().map(|unit| {
            let mut states = BTreeMap::new();
            for &position in graph.file_record_positions(unit).iter() {
                let Some((resolution, identity)) = graph.record_state(position) else {
                    continue;
                };
                for contribution in graph.record_contributions(position) {
                    if let Some(place) = contribution.source().filter(|place| place.unit() == unit)
                    {
                        states.insert(
                            contribution.key().reference().clone(),
                            (resolution, identity.cloned(), place.clone()),
                        );
                    }
                }
            }
            (unit.clone(), states)
        });
        Self(states.collect())
    }

    /// The files whose declarations `graph` records as these states do, among those `asked`
    /// holds for.
    pub(super) fn standing_in(
        &self,
        graph: &NormalizedGraph,
        asked: impl Fn(&SourceUnitId) -> bool,
    ) -> BTreeSet<&SourceUnitId> {
        let units = self.0.keys().filter(|unit| asked(unit));
        let units = units.collect::<Vec<_>>();
        let now = Self::of(graph, units.iter().copied());
        let standing = units.into_iter();
        standing
            .filter(|unit| self.0.get(*unit) == now.0.get(*unit))
            .collect()
    }

    pub(super) fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let files = btree_material_bytes::<SourceUnitId, BTreeMap<ContributionReference, State>>(
            self.0.len(),
        );
        let mut size = (files, tracker);
        for (unit, states) in &self.0 {
            let rows = btree_material_bytes::<ContributionReference, State>(states.len());
            let (heap, tracker) = unit.get_heap_size_with_tracker(size.1);
            size = (size.0.saturating_add(rows).saturating_add(heap), tracker);
            for (reference, (_, identity, place)) in states {
                let (reference, tracker) = reference.get_heap_size_with_tracker(size.1);
                let (identity, tracker) = identity.get_heap_size_with_tracker(tracker);
                let (place, tracker) = place.get_heap_size_with_tracker(tracker);
                let heap = reference.saturating_add(identity).saturating_add(place);
                size = (size.0.saturating_add(heap), tracker);
            }
        }
        size
    }
}

/// What the declarations of one file at one range were, each with its present place.
type Moves = Vec<(NormalizedTarget, Option<DeclarationBinding>)>;

/// The declarations of the files that moved between two graphs.
#[derive(Debug, Default)]
pub(crate) struct Places(BTreeMap<SourceUnitId, BTreeMap<(u64, u64), Moves>>);

impl Places {
    /// Where the declarations that `before` has in `units` stand in `now`.
    #[rift_tracing::timed("analysis.moved_places", component = "analysis")]
    pub(super) fn between<'unit>(
        before: &NormalizedGraph,
        now: &NormalizedGraph,
        units: impl IntoIterator<Item = &'unit SourceUnitId>,
    ) -> Self {
        let mut places = BTreeMap::new();
        for unit in units {
            let mut moves = BTreeMap::<_, Moves>::new();
            for &position in before.file_record_positions(unit).iter() {
                for contribution in before.record_contributions(position) {
                    let held = contribution.source().filter(|held| held.unit() == unit);
                    let reference = contribution.key().reference();
                    let Some((held, target)) = held.zip(target(before, position, reference)) else {
                        continue;
                    };
                    let present = present(now, reference, &target);
                    let present = present.filter(|present| present.unit() == unit);
                    let place = moves.entry(span(held)).or_default();
                    place.push((target, present.cloned()));
                }
            }
            places.insert(unit.clone(), moves);
        }
        Self(places)
    }

    /// The files whose declarations can have moved.
    pub(super) fn units(&self) -> impl Iterator<Item = &SourceUnitId> {
        self.0.keys()
    }

    /// Whether a declaration of the file `unit` can have moved.
    pub(crate) fn covers(&self, unit: &SourceUnitId) -> bool {
        self.0.contains_key(unit)
    }

    /// The present place of the declaration `row` names: its own when the file of the
    /// declaration is as it was, and `None` when the row does not tell which one it names or
    /// that one is gone.
    pub(super) fn of<'place>(
        &'place self,
        row: &'place StaticOccurrence,
    ) -> Option<&'place DeclarationBinding> {
        let held = row.target_binding.as_ref()?;
        let Some(moves) = self.0.get(held.unit()) else {
            return Some(held);
        };
        let there = moves.get(&span(held))?.iter();
        let mut named = there.filter(|(target, _)| *target == row.target);
        let (_, first) = named.next()?;
        named
            .all(|(_, present)| present == first)
            .then_some(first.as_ref())?
    }

    /// Whether `row` can be taken over: it names no declaration, or one whose present place
    /// is known.
    pub(crate) fn places(&self, row: &StaticOccurrence) -> bool {
        row.target_binding.is_none() || self.of(row).is_some()
    }

    /// A replacement only when the declaration this row names moved or disappeared.
    pub(super) fn replacement(&self, row: &StaticOccurrence) -> Option<StaticOccurrence> {
        let binding = self.of(row);
        (binding != row.target_binding.as_ref()).then(|| StaticOccurrence {
            target_binding: binding.cloned(),
            ..row.clone()
        })
    }
}

const fn span(binding: &DeclarationBinding) -> (u64, u64) {
    (binding.range().start(), binding.range().end())
}

/// What a row names the declaration `reference` by, whose record is at `position`.
fn target(
    graph: &NormalizedGraph,
    position: usize,
    reference: &ContributionReference,
) -> Option<NormalizedTarget> {
    let (state, identity) = graph.record_state(position)?;
    match state {
        SymbolResolution::Established => Some(NormalizedTarget::Symbol(identity?.clone())),
        SymbolResolution::Unresolved => Some(NormalizedTarget::Contribution(reference.clone())),
        SymbolResolution::Conflicting => None,
    }
}

/// The place of the declaration `reference` in `graph`, while a row names it by `held`.
fn present<'graph>(
    graph: &'graph NormalizedGraph,
    reference: &ContributionReference,
    held: &NormalizedTarget,
) -> Option<&'graph DeclarationBinding> {
    let position = graph.record_position_for(reference)?;
    if target(graph, position, reference)? != *held {
        return None;
    }
    let mut members = graph.record_contributions(position);
    members
        .find(|member| member.key().reference() == reference)?
        .source()
}
