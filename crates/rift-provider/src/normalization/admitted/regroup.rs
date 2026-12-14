//! Re-groups exact syntax rows where physical associations changed. Equal bindings
//! lie in the same source unit. Equal identity anchors can connect different units.

use std::collections::BTreeSet;

use rift_core::{IndexRevision, SourceUnitId, SymbolRecord};
use rift_error::RiftError;
use rift_protocol::identity::SymbolAddress;

use super::{Layout, Membership, RecordOrdinals};
use crate::normalization::{
    AssociationCandidate, NormalizedGraph, build_records, group_contributions, records::Builder,
    sort_candidates,
};
use crate::publication::{ProviderPublication, SourcePart};

const ROWS_MAX: usize = 65_536;
const ROUNDS_MAX: usize = 8;
const ANCHOR_CHECKS_MAX: usize = 2_000_000;

struct Changed {
    previous: Vec<usize>,
    current: Vec<usize>,
}

impl Changed {
    fn closed(
        old: &ProviderPublication,
        now: &ProviderPublication,
        units: &mut BTreeSet<SourceUnitId>,
    ) -> Option<Self> {
        let before = old.source_parts()?.collect::<Vec<_>>();
        let after = now.source_parts()?.collect::<Vec<_>>();
        let mut left = ANCHOR_CHECKS_MAX;
        for _ in 0..ROUNDS_MAX {
            let mut anchors = BTreeSet::new();
            let previous = selected(&before, units, &mut anchors)?;
            let current = selected(&after, units, &mut anchors)?;
            if previous.len() == old.len() || current.len() == now.len() {
                return None;
            }
            let mut more = BTreeSet::new();
            for part in before.iter().chain(&after) {
                if units.contains(part.unit) || more.contains(part.unit) {
                    continue;
                }
                let Some((min, max)) = part.anchors else {
                    continue;
                };
                if anchors
                    .range::<&SymbolAddress, _>(min..=max)
                    .next()
                    .is_none()
                {
                    continue;
                }
                for row in part.rows {
                    left = left.checked_sub(1)?;
                    if row.identity_anchor().is_some_and(|id| anchors.contains(id)) {
                        more.insert(part.unit.clone());
                        break;
                    }
                }
            }
            if more.is_empty() {
                return Some(Self { previous, current });
            }
            units.append(&mut more);
        }
        None
    }
}

fn selected<'a>(
    parts: &[SourcePart<'a>],
    units: &BTreeSet<SourceUnitId>,
    anchors: &mut BTreeSet<&'a SymbolAddress>,
) -> Option<Vec<usize>> {
    let mut positions = Vec::new();
    for part in parts.iter().filter(|p| units.contains(p.unit)) {
        if positions.len().saturating_add(part.rows.len()) > ROWS_MAX {
            return None;
        }
        positions.extend(part.start..part.start + part.rows.len());
        anchors.extend(part.rows.iter().filter_map(|row| row.identity_anchor()));
    }
    Some(positions)
}

pub(super) fn membership(
    held: &NormalizedGraph,
    old: &ProviderPublication,
    now: &ProviderPublication,
    previous: &RecordOrdinals,
    layout: &mut Layout,
    revision: IndexRevision,
    reason: &'static str,
) -> Result<Option<Membership>, RiftError> {
    let Some(changed) = Changed::closed(old, now, &mut layout.moved_units) else {
        return Ok(None);
    };
    let dirty = changed
        .previous
        .iter()
        .map(|&p| previous.records[p])
        .collect::<BTreeSet<_>>();
    let current = changed
        .current
        .iter()
        .map(|&ordinal| now.at(ordinal).expect("selected provider position"))
        .collect::<Vec<_>>();
    let mut groups = group_contributions(&current);
    let mut local = RecordOrdinals {
        roots: Vec::new(),
        records: vec![0; current.len()],
    };
    let (fresh, _) = build_records(
        revision,
        &current,
        &groups.anchors,
        &mut groups.groups,
        &groups.conflicting,
        Some(&mut local),
    )?;
    // Relative provider order is unchanged within each closed component.
    let merge = MergeInputs {
        held,
        now,
        previous,
        layout,
        revision,
    };
    let Some((records, ordinals)) = merge_records(&merge, &changed, &dirty, &local, fresh) else {
        return Ok(None);
    };
    let Some(candidates) = candidates(held, old, previous, &dirty, groups.candidates) else {
        return Ok(None);
    };
    Ok(Some(Membership {
        records,
        ordinals,
        candidates,
        work: (reason, held.record_count() - dirty.len()),
    }))
}

fn candidates(
    held: &NormalizedGraph,
    old: &ProviderPublication,
    previous: &RecordOrdinals,
    dirty: &BTreeSet<usize>,
    mut current: Vec<AssociationCandidate>,
) -> Option<Vec<AssociationCandidate>> {
    for candidate in &held.candidates {
        let a = previous.records[old.ordinal(candidate.source.symbol())?];
        let b = previous.records[old.ordinal(candidate.target.symbol())?];
        if dirty.contains(&a) != dirty.contains(&b) {
            return None;
        }
        if !dirty.contains(&a) {
            current.push(candidate.clone());
        }
    }
    sort_candidates(&mut current);
    Some(current)
}

struct Merge<'a> {
    rows: Builder<'a>,
    ordinals: RecordOrdinals,
    local_ranks: Vec<usize>,
    carried_ranks: Vec<usize>,
}

struct MergeInputs<'a> {
    held: &'a NormalizedGraph,
    now: &'a ProviderPublication,
    previous: &'a RecordOrdinals,
    layout: &'a Layout,
    revision: IndexRevision,
}

fn merge_records(
    input: &MergeInputs<'_>,
    changed: &Changed,
    dirty: &BTreeSet<usize>,
    local: &RecordOrdinals,
    fresh: Vec<SymbolRecord>,
) -> Option<(crate::normalization::records::Records, RecordOrdinals)> {
    let MergeInputs {
        held,
        now,
        previous,
        layout,
        revision,
    } = *input;
    let mut merged = Merge {
        rows: Builder::new(&held.records, revision, now.revision()),
        ordinals: RecordOrdinals {
            roots: Vec::with_capacity(held.record_count() - dirty.len() + fresh.len()),
            records: vec![0; now.len()],
        },
        local_ranks: Vec::with_capacity(fresh.len()),
        carried_ranks: vec![usize::MAX; held.record_count()],
    };
    let mut fresh = local
        .roots
        .iter()
        .map(|&root| changed.current[root])
        .zip(fresh)
        .peekable();
    for (position, &root) in previous.roots.iter().enumerate() {
        if dirty.contains(&position) {
            continue;
        }
        let root = layout.current_ordinal(root)?;
        while let Some((ordinal, row)) = fresh.next_if(|(next, _)| *next < root) {
            merged.add(ordinal, row);
        }
        merged.carried_ranks[position] = merged.rows.len();
        merged.ordinals.roots.push(root);
        merged.rows.carry(position)?;
    }
    for (ordinal, row) in fresh {
        merged.add(ordinal, row);
    }
    for run in &layout.matched {
        for offset in 0..run.len {
            merged.ordinals.records[run.after + offset] =
                merged.carried_ranks[previous.records[run.before + offset]];
        }
    }
    for (&ordinal, &rank) in changed.current.iter().zip(&local.records) {
        merged.ordinals.records[ordinal] = merged.local_ranks[rank];
    }
    Some((merged.rows.finish(), merged.ordinals))
}

impl Merge<'_> {
    fn add(&mut self, root: usize, row: SymbolRecord) {
        self.local_ranks.push(self.rows.len());
        self.ordinals.roots.push(root);
        self.rows.add(row);
    }
}
