//! Carries record membership across exact syntax publications when their associations agree.

mod regroup;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::{
    ContributionReference, DeclarationBinding, IndexRevision, SourceRevision, SourceUnitId,
    SymbolRecord, SymbolResolution, TreeRevision,
};
use rift_error::RiftError;

use super::{CarriedMembership, NormalizedGraph, normalize_edges};
use crate::{ProviderPublication, PublicationSet};

#[derive(Debug)]
pub(super) struct RecordOrdinals {
    /// Provider ordinal of the union root, in emitted record order.
    pub(super) roots: Vec<usize>,
    /// Record position of each provider row.
    pub(super) records: Vec<usize>,
}

impl RecordOrdinals {
    pub(super) fn for_publication(set: &PublicationSet, count: usize) -> Option<Self> {
        let provider = sole_provider(set)?;
        (provider.len() == count).then(|| Self {
            roots: Vec::new(),
            records: vec![0; count],
        })
    }

    pub(super) fn position(
        &self,
        set: &PublicationSet,
        reference: &ContributionReference,
    ) -> Option<usize> {
        let index = set
            .provider(reference.provider())?
            .ordinal(reference.symbol())?;
        self.records.get(index).copied()
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.roots
            .capacity()
            .saturating_add(self.records.capacity())
            .saturating_mul(std::mem::size_of::<usize>())
    }
}

pub(super) fn sole_provider(set: &PublicationSet) -> Option<&ProviderPublication> {
    let mut providers = set.publications();
    let first = providers.next()?;
    (providers.next().is_none() && first.provider().as_str() == "syntax").then_some(first)
}

struct Run {
    before: usize,
    after: usize,
    len: usize,
}

#[derive(Default)]
struct Layout {
    matched: Vec<Run>,
    added: Vec<usize>,
    removed: Vec<usize>,
    moved_units: BTreeSet<SourceUnitId>,
    /// Whether a row that stays has another address, so its unit can belong to other groups.
    readdressed: bool,
}

impl Layout {
    fn current_ordinal(&self, old: usize) -> Option<usize> {
        let i = self
            .matched
            .partition_point(|run| run.before <= old)
            .checked_sub(1)?;
        let run = &self.matched[i];
        let offset = old - run.before;
        (offset < run.len).then_some(run.after + offset)
    }

    fn keep(&mut self, before: usize, after: usize, len: usize) {
        if let Some(last) = self.matched.last_mut()
            && before == last.before + last.len
            && after == last.after + last.len
        {
            last.len += len;
        } else {
            self.matched.push(Run { before, after, len });
        }
    }

    fn align(held: &ProviderPublication, current: &ProviderPublication) -> Option<Self> {
        let mut layout = Self::default();
        let (mut i, mut j) = (0, 0);
        while i < held.len() || j < current.len() {
            if let Some(shared) = held.shared_source(i, current, j) {
                layout.keep(i, j, shared.len);
                i += shared.len;
                j += shared.len;
                continue;
            }
            let prior = held.template(i);
            let next = current.template(j);
            if let (Some(a), Some(b)) = (prior, next)
                && a.key().reference() == b.key().reference()
            {
                if a.identity_anchor() != b.identity_anchor()
                    || a.candidate_binding() != b.candidate_binding()
                {
                    layout.moved_units.insert(a.source()?.unit().clone());
                    layout.readdressed = true;
                }
                if a.source() != b.source() {
                    let (a, b) = (a.source()?, b.source()?);
                    if a.unit() != b.unit() {
                        return None;
                    }
                    layout.moved_units.insert(a.unit().clone());
                }
                layout.keep(i, j, 1);
                i += 1;
                j += 1;
            } else if let Some(b) = next
                && held.ordinal(b.key().reference().symbol()).is_none()
            {
                layout.moved_units.insert(b.source()?.unit().clone());
                layout.added.push(j);
                j += 1;
            } else if let Some(a) = prior
                && current.ordinal(a.key().reference().symbol()).is_none()
            {
                layout.moved_units.insert(a.source()?.unit().clone());
                layout.removed.push(i);
                i += 1;
            } else {
                return None;
            }
        }
        Some(layout)
    }

    /// Each old physical equality class must map bijectively to a current class.
    /// Added and removed rows must each own a distinct binding and an isolated anchor.
    fn same_associations(
        &self,
        old: &ProviderPublication,
        now: &ProviderPublication,
    ) -> Result<(), &'static str> {
        if self.readdressed {
            return Err("regrouped_address");
        }
        let mut additions = BTreeSet::new();
        let mut removals = BTreeSet::new();
        let mut changed_anchors = BTreeSet::new();
        for (rows, positions, bindings) in [
            (old, &self.removed, &mut removals),
            (now, &self.added, &mut additions),
        ] {
            for &i in positions {
                let Some(row) = rows.template(i) else {
                    return Err("regrouped_missing_binding");
                };
                let Some(binding) = row.source() else {
                    return Err("regrouped_missing_binding");
                };
                if !bindings.insert(coordinates(binding)) {
                    return Err("regrouped_duplicate_binding");
                }
                if row
                    .identity_anchor()
                    .is_some_and(|anchor| !changed_anchors.insert(anchor))
                {
                    return Err("regrouped_duplicate_anchor");
                }
            }
        }
        let mut forward = BTreeMap::new();
        let mut reverse = BTreeMap::new();
        for run in &self.matched {
            let mut offset = 0;
            while offset < run.len {
                let a_pos = run.before + offset;
                let b_pos = run.after + offset;
                if let Some(shared) = old.shared_source(a_pos, now, b_pos)
                    && !self.moved_units.contains(shared.unit)
                    && shared.anchors.is_none_or(|(min, max)| {
                        changed_anchors
                            .range::<&rift_protocol::identity::SymbolAddress, _>(min..=max)
                            .next()
                            .is_none()
                    })
                {
                    offset += shared.len.min(run.len - offset);
                    continue;
                }
                offset += 1;
                let (Some(a), Some(b)) = (old.template(a_pos), now.template(b_pos)) else {
                    return Err("regrouped_missing_binding");
                };
                if a.identity_anchor()
                    .is_some_and(|anchor| changed_anchors.contains(anchor))
                {
                    return Err("regrouped_shared_anchor");
                }
                let Some(a) = a
                    .source()
                    .filter(|binding| self.moved_units.contains(binding.unit()))
                else {
                    continue;
                };
                let b = b.source().ok_or("regrouped_missing_binding")?;
                let (a, b) = (coordinates(a), coordinates(b));
                if removals.contains(&a) || additions.contains(&b) {
                    return Err("regrouped_binding_claim");
                }
                if forward.insert(a, b).is_some_and(|prior| prior != b) {
                    return Err("regrouped_binding_split");
                }
                if reverse.insert(b, a).is_some_and(|prior| prior != a) {
                    return Err("regrouped_binding_merge");
                }
            }
        }
        Ok(())
    }
}

fn coordinates(binding: &DeclarationBinding) -> (&SourceUnitId, u64, u64) {
    (
        binding.unit(),
        binding.range().start(),
        binding.range().end(),
    )
}

fn checked_layout(
    old: &ProviderPublication,
    now: &ProviderPublication,
    previous: (SourceRevision, TreeRevision),
    current: (SourceRevision, TreeRevision),
) -> Result<Layout, &'static str> {
    if !old.exact_sources(previous) || !now.exact_sources(current) {
        return Err("scope_or_equivalence");
    }
    let layout = Layout::align(old, now).ok_or("declaration_order")?;
    Ok(layout)
}

pub(super) type Rebuild = Result<NormalizedGraph, &'static str>;

pub(super) fn rebuild(
    held: &NormalizedGraph,
    publications: &Arc<PublicationSet>,
    index_revision: IndexRevision,
    source_revision: SourceRevision,
    tree_revision: TreeRevision,
) -> Result<Rebuild, RiftError> {
    let (Some(old), Some(now), Some(previous)) = (
        sole_provider(&held.publications),
        sole_provider(publications),
        &held.ordinals,
    ) else {
        return Ok(Err("provider"));
    };
    let mut layout = match checked_layout(
        old,
        now,
        (held.source_revision, held.tree_revision),
        (source_revision, tree_revision),
    ) {
        Ok(layout) => layout,
        Err(reason) => return Ok(Err(reason)),
    };

    let membership = match layout.same_associations(old, now) {
        Ok(()) => carry_membership(held, now, previous, &layout, index_revision)?,
        Err(reason) => regroup::membership(
            held,
            old,
            now,
            previous,
            &mut layout,
            index_revision,
            reason,
        )?
        .ok_or("physical_binding_or_claimant"),
    };
    let Membership {
        records,
        ordinals,
        candidates,
        work,
    } = match membership {
        Ok(membership) => membership,
        Err(reason) => return Ok(Err(reason)),
    };
    let (references, edges) = normalize_edges(
        index_revision,
        now.relations(),
        |row| now.current_key(row),
        |i| records.template(i).and_then(SymbolRecord::identity),
        |reference| ordinals.position(publications, reference),
        &|_| None,
    );
    Ok(Ok(NormalizedGraph {
        index_revision,
        source_revision,
        tree_revision,
        publications: Arc::clone(publications),
        records,
        records_by_contribution: BTreeMap::new(),
        ordinals: Some(ordinals),
        group_work: work,
        carried_membership: Some(CarriedMembership {
            publication: Arc::downgrade(&held.publications),
            moved_units: layout.moved_units,
        }),
        candidates,
        references,
        edges,
        reference_files: std::sync::OnceLock::new(),
        edge_files: std::sync::OnceLock::new(),
        record_files: std::sync::OnceLock::new(),
    }))
}

struct Membership {
    records: super::records::Records,
    ordinals: RecordOrdinals,
    candidates: Vec<super::AssociationCandidate>,
    work: (&'static str, usize),
}

fn carry_membership(
    held: &NormalizedGraph,
    now: &ProviderPublication,
    previous: &RecordOrdinals,
    layout: &Layout,
    index_revision: IndexRevision,
) -> Result<Result<Membership, &'static str>, RiftError> {
    let count = now.len();
    let expected = held
        .record_count()
        .saturating_sub(layout.removed.len())
        .saturating_add(layout.added.len());
    let mut records = super::records::Builder::new(&held.records, index_revision, now.revision());
    let mut ordinals = RecordOrdinals {
        roots: Vec::with_capacity(expected),
        records: vec![0; count],
    };
    let mut old_to_new = vec![usize::MAX; held.records.len()];
    let mut added = layout.added.iter().copied().peekable();
    for (old_position, &root) in previous.roots.iter().enumerate() {
        let Some(current_root) = layout.current_ordinal(root) else {
            if held
                .records
                .template(old_position)
                .is_none_or(|record| record.contributions().len() != 1)
            {
                return Ok(Err("removed_group"));
            }
            continue;
        };
        while added.peek().is_some_and(|&i| i < current_root) {
            let i = added.next().expect("peeked addition");
            singleton(&mut records, &mut ordinals, now, index_revision, i)?;
        }
        old_to_new[old_position] = records.len();
        ordinals.roots.push(current_root);
        if records.carry(old_position).is_none() {
            return Ok(Err("removed_member"));
        }
    }
    for i in added {
        singleton(&mut records, &mut ordinals, now, index_revision, i)?;
    }
    for run in &layout.matched {
        for offset in 0..run.len {
            let rank = old_to_new[previous.records[run.before + offset]];
            if rank == usize::MAX {
                return Ok(Err("removed_member"));
            }
            ordinals.records[run.after + offset] = rank;
        }
    }
    let records = records.finish();
    Ok(Ok(Membership {
        records,
        ordinals,
        candidates: held.candidates.clone(),
        work: ("carried", held.records.len() - layout.removed.len()),
    }))
}

fn singleton(
    records: &mut super::records::Builder<'_>,
    ordinals: &mut RecordOrdinals,
    provider: &ProviderPublication,
    revision: IndexRevision,
    index: usize,
) -> Result<(), RiftError> {
    let row = provider
        .template(index)
        .expect("added ordinal from checked current publication");
    let anchor = row.identity_anchor().cloned();
    let resolution = if anchor.is_some() {
        SymbolResolution::Established
    } else {
        SymbolResolution::Unresolved
    };
    ordinals.roots.push(index);
    ordinals.records[index] = records.len();
    records.add(SymbolRecord::singleton(
        revision,
        anchor,
        resolution,
        provider.current_key(row),
    )?);
    Ok(())
}
