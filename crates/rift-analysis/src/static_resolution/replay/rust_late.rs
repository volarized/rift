//! Holds the output of the late Rust passes for the next publication of the same Rust
//! selection.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::SourceUnitId;
use rift_protocol::read::EdgeKind;
use rift_syntax::{ByteRange, StaticCall};

use super::super::occurrence_rows::PrimaryRows;
use super::super::{ExternalOccurrence, StaticResolution, Work};

/// Call sites one file's extern crate pass resolved, in pass order.
pub(in crate::static_resolution) type Recovered = Vec<(SourceUnitId, BTreeSet<ByteRange>)>;

/// Positions the late Rust passes mark, relative to the first row they add.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Starts {
    extern_alias: Option<(usize, usize)>,
    receiver: Option<usize>,
    generic: Option<usize>,
    library_root: Option<usize>,
    crate_paths: Option<usize>,
    crate_visibility: Option<usize>,
    argument_value: Option<usize>,
    import_qualifier: Option<usize>,
    shorthand: Option<usize>,
    shared: Option<usize>,
    parent_module: Option<usize>,
}

/// The primary and deferred results the late Rust passes read from the resolution.
#[derive(Debug, PartialEq, Eq)]
struct Inputs {
    parent_sites: BTreeMap<SourceUnitId, BTreeSet<ByteRange>>,
    extern_candidates: BTreeMap<SourceUnitId, Vec<StaticCall>>,
}

impl Inputs {
    fn of(resolution: &StaticResolution) -> Self {
        Self {
            parent_sites: resolution.rust_call_parent_sites.clone(),
            extern_candidates: resolution.rust_extern_candidates.clone(),
        }
    }

    fn hold(&self, resolution: &StaticResolution) -> bool {
        self.parent_sites == resolution.rust_call_parent_sites
            && self.extern_candidates == resolution.rust_extern_candidates
    }
}

/// What the late Rust passes added to one resolution, and the work they charged.
#[derive(Debug)]
pub(in crate::static_resolution) struct RustLate {
    inputs: Inputs,
    rows: Option<PrimaryRows>,
    external: Vec<ExternalOccurrence>,
    recovered: Recovered,
    omitted: BTreeMap<EdgeKind, u64>,
    unit_omitted: Vec<(SourceUnitId, EdgeKind, u64)>,
    unresolved_sites: usize,
    starts: Starts,
    /// The work left when the passes started.
    start: usize,
    used: usize,
    /// Whether the passes ended on the work budget.
    exhausted: bool,
}

/// The resolution counts before the late Rust passes add to them.
pub(in crate::static_resolution) struct Before {
    inputs: Inputs,
    occurrences: usize,
    external: usize,
    budget: usize,
}

impl Before {
    /// Seals the earlier rows so the late Rust rows form one chunk of their own.
    pub(in crate::static_resolution) fn capture(
        resolution: &mut StaticResolution,
        budget: usize,
    ) -> Self {
        resolution.occurrences.seal();
        Self {
            inputs: Inputs::of(resolution),
            occurrences: resolution.occurrences.len(),
            external: resolution.external.len(),
            budget,
        }
    }
}

/// The additive counts right after the extern crate pass, which is the only late Rust
/// pass that lowers counts.
pub(in crate::static_resolution) struct AfterExtern {
    omitted: BTreeMap<EdgeKind, u64>,
    unit_omitted: BTreeMap<SourceUnitId, BTreeMap<EdgeKind, u64>>,
    unresolved_sites: usize,
}

impl AfterExtern {
    pub(in crate::static_resolution) fn capture(resolution: &StaticResolution) -> Self {
        Self {
            omitted: resolution.omitted.clone(),
            unit_omitted: resolution
                .edge_calls
                .iter()
                .filter(|(_, coverage)| !coverage.omitted.is_empty())
                .map(|(unit, coverage)| (unit.clone(), coverage.omitted.clone()))
                .collect(),
            unresolved_sites: resolution.unresolved_sites,
        }
    }

    /// Per-unit additions made after the extern pass has applied its recoveries.
    fn unit_omission_changes(
        &self,
        resolution: &StaticResolution,
    ) -> Option<Vec<(SourceUnitId, EdgeKind, u64)>> {
        let mut added = Vec::new();
        for (unit, coverage) in &resolution.edge_calls {
            let earlier = self.unit_omitted.get(unit);
            if earlier.is_some_and(|earlier| {
                earlier
                    .keys()
                    .any(|kind| !coverage.omitted.contains_key(kind))
            }) {
                return None;
            }
            for (&kind, &count) in &coverage.omitted {
                let earlier = earlier
                    .and_then(|rows| rows.get(&kind))
                    .copied()
                    .unwrap_or_default();
                let increase = count.checked_sub(earlier)?;
                if increase != 0 {
                    added.push((unit.clone(), kind, increase));
                }
            }
        }
        Some(added)
    }
}

impl RustLate {
    /// Takes what the passes added since `before`.
    pub(in crate::static_resolution) fn capture(
        resolution: &mut StaticResolution,
        before: Before,
        after_extern: &AfterExtern,
        recovered: Recovered,
        (remaining, exhausted): (usize, bool),
    ) -> Option<Arc<Self>> {
        let relative = |start: Option<usize>| -> Option<Option<usize>> {
            match start {
                None => Some(None),
                Some(start) => start.checked_sub(before.occurrences).map(Some),
            }
        };
        let extern_alias = match resolution.rust_extern_alias_start {
            None => None,
            Some((rows, external)) => Some((
                rows.checked_sub(before.occurrences)?,
                external.checked_sub(before.external)?,
            )),
        };
        let starts = Starts {
            extern_alias,
            receiver: relative(resolution.rust_receiver_start)?,
            generic: relative(resolution.rust_generic_start)?,
            library_root: relative(resolution.rust_library_root_start)?,
            crate_paths: relative(resolution.rust_crate_paths_start)?,
            crate_visibility: relative(resolution.rust_crate_visibility_start)?,
            argument_value: relative(resolution.rust_argument_value_start)?,
            import_qualifier: relative(resolution.rust_import_qualifier_start)?,
            shorthand: relative(resolution.rust_shorthand_start)?,
            shared: relative(resolution.rust_shared_start)?,
            parent_module: relative(resolution.rust_parent_module_start)?,
        };
        let mut omitted = BTreeMap::new();
        for (&kind, &count) in &resolution.omitted {
            let earlier = after_extern.omitted.get(&kind).copied().unwrap_or_default();
            let added = count.checked_sub(earlier)?;
            if added != 0 {
                omitted.insert(kind, added);
            }
        }
        if after_extern
            .omitted
            .keys()
            .any(|kind| !resolution.omitted.contains_key(kind))
        {
            return None;
        }
        let unit_omitted = after_extern.unit_omission_changes(resolution)?;
        let unresolved_sites = resolution
            .unresolved_sites
            .checked_sub(after_extern.unresolved_sites)?;
        let rows = resolution.occurrences.seal().map(|rows| Arc::clone(rows));
        Some(Arc::new(Self {
            inputs: before.inputs,
            rows,
            external: resolution.external.get(before.external..)?.to_vec(),
            recovered,
            omitted,
            unit_omitted,
            unresolved_sites,
            starts,
            start: before.budget,
            used: before.budget.checked_sub(remaining)?,
            exhausted,
        }))
    }

    /// Whether the passes run again on `resolution` from `work` would charge and add the
    /// same, given the same Rust selection. The call parent sites and extern candidates
    /// they read must be equal. A complete run repeats under any budget that covers its
    /// work. A run that ended on the budget repeats only from the same work left, where
    /// it ends at the same charge.
    pub(in crate::static_resolution) fn repeats_under(
        &self,
        resolution: &StaticResolution,
        work: &Work,
    ) -> bool {
        let remaining = work.budget.remaining();
        !work.exhausted
            && self.inputs.hold(resolution)
            && if self.exhausted {
                remaining == self.start
            } else {
                self.used <= remaining
            }
    }

    /// Charges the held work and ends the budget where the recorded run ended it.
    pub(in crate::static_resolution) fn charge(&self, work: &mut Work) {
        work.budget = rift_core::LoopBudget::new(work.budget.remaining() - self.used);
        work.exhausted = self.exhausted;
    }

    /// The rows to keep whole in the publication, so the next one can share them.
    pub(in crate::static_resolution) fn rows(&self) -> Option<&PrimaryRows> {
        self.rows.as_ref()
    }

    /// Adds the held output in the order the passes produced it.
    pub(in crate::static_resolution) fn append_into(&self, resolution: &mut StaticResolution) {
        // The extern crate pass consumes every candidate, resolved or not.
        resolution.rust_extern_candidates.clear();
        resolution.occurrences.seal();
        let rows = resolution.occurrences.len();
        let external = resolution.external.len();
        for (unit, resolved) in &self.recovered {
            if let Some(coverage) = resolution.edge_calls.get_mut(unit) {
                coverage
                    .unresolved
                    .retain(|range| !resolved.contains(range));
                coverage.recover(EdgeKind::Calls, resolved.len());
            }
            if let Some(remaining) = resolution.omitted.get_mut(&EdgeKind::Calls) {
                let recovered = u64::try_from(resolved.len()).unwrap_or(u64::MAX);
                *remaining = remaining.saturating_sub(recovered);
                if *remaining == 0 {
                    resolution.omitted.remove(&EdgeKind::Calls);
                }
            }
            resolution.unresolved_sites =
                resolution.unresolved_sites.saturating_sub(resolved.len());
        }
        if let Some(held) = &self.rows {
            resolution.occurrences.append_chunk(Arc::clone(held));
        }
        resolution.external.extend_from_slice(&self.external);
        for (&kind, &count) in &self.omitted {
            let total = resolution.omitted.entry(kind).or_default();
            *total = total.saturating_add(count);
        }
        for (unit, kind, count) in &self.unit_omitted {
            if let Some(coverage) = resolution.edge_calls.get_mut(unit) {
                coverage.add_omission(*kind, *count);
            }
        }
        resolution.unresolved_sites += self.unresolved_sites;
        let at = |start: Option<usize>| start.map(|start| rows + start);
        let starts = self.starts;
        resolution.rust_extern_alias_start = starts
            .extern_alias
            .map(|(row, held)| (rows + row, external + held));
        resolution.rust_receiver_start = at(starts.receiver);
        resolution.rust_generic_start = at(starts.generic);
        resolution.rust_library_root_start = at(starts.library_root);
        resolution.rust_crate_paths_start = at(starts.crate_paths);
        resolution.rust_crate_visibility_start = at(starts.crate_visibility);
        resolution.rust_argument_value_start = at(starts.argument_value);
        resolution.rust_import_qualifier_start = at(starts.import_qualifier);
        resolution.rust_shorthand_start = at(starts.shorthand);
        resolution.rust_shared_start = at(starts.shared);
        resolution.rust_parent_module_start = at(starts.parent_module);
    }

    pub(in crate::static_resolution) fn bytes(&self) -> usize {
        let inputs = self
            .inputs
            .extern_candidates
            .values()
            .map(|calls| calls.capacity() * std::mem::size_of::<StaticCall>())
            .chain(
                self.inputs
                    .parent_sites
                    .values()
                    .map(|sites| sites.len() * std::mem::size_of::<ByteRange>()),
            )
            .fold(0_usize, usize::saturating_add);
        let rows = self.rows.as_ref().map_or(inputs, |rows| {
            rows.capacity()
                .saturating_mul(std::mem::size_of::<super::super::StaticOccurrence>())
                .saturating_add(inputs)
        });
        let unit_omitted = self.unit_omitted.iter().fold(
            self.unit_omitted
                .capacity()
                .saturating_mul(std::mem::size_of::<(SourceUnitId, EdgeKind, u64)>()),
            |bytes, (unit, _, _)| bytes.saturating_add(get_size2::GetSize::get_heap_size(unit)),
        );
        rows.saturating_add(
            self.external
                .capacity()
                .saturating_mul(std::mem::size_of::<ExternalOccurrence>()),
        )
        .saturating_add(unit_omitted)
    }
}
