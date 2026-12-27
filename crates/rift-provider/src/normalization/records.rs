//! Carries normalized membership from an admitted syntax publication. Only the
//! revisioned record keys change when a checked group survives in the new graph.
//!
//! A carried layout reads its records from shared segments: the root, then one layer per
//! publication that added records, holding only the records that publication added.
//! Earlier layers stay shared with every layout that still reads them until a fold copies
//! their survivors into one layer.

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use get_size2::GetSizeTracker;
use rift_core::{ContributionKey, IndexRevision, ProviderRevision, SymbolRecord};

/// Added layers a carried layout reads before a fold copies their survivors into one.
const LAYERS_MAX: usize = 16;

#[cfg(test)]
thread_local! {
    /// How many records this thread read from any layout.
    pub(super) static RECORDS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_read(records: usize) {
    RECORDS_READ.set(RECORDS_READ.get() + records);
}

#[derive(Debug)]
pub(super) enum Records {
    Dense(Arc<Vec<SymbolRecord>>),
    Carried(Carried),
}

#[derive(Debug)]
pub(super) struct Carried {
    /// The root, then the added layers, oldest first.
    segments: Vec<Arc<Vec<SymbolRecord>>>,
    runs: Vec<Run>,
    index: IndexRevision,
    provider: ProviderRevision,
    materialized: OnceLock<Vec<SymbolRecord>>,
}

#[derive(Clone, Copy, Debug)]
struct Run {
    /// Exclusive position at the end of the run in the current graph.
    end: usize,
    /// First position within the run's segment.
    first: usize,
    /// Index of the run's segment; the root is 0.
    segment: usize,
}

impl Carried {
    fn locate(&self, position: usize) -> Option<(usize, usize)> {
        let i = self.runs.partition_point(|run| run.end <= position);
        let run = self.runs.get(i)?;
        let start = if i == 0 { 0 } else { self.runs[i - 1].end };
        Some((run.segment, run.first + (position - start)))
    }

    fn template(&self, position: usize) -> Option<&SymbolRecord> {
        let (segment, offset) = self.locate(position)?;
        self.segments.get(segment)?.get(offset)
    }

    fn rebind(&self, record: &SymbolRecord) -> SymbolRecord {
        let key = |old: &ContributionKey| {
            ContributionKey::new(
                old.reference().provider().clone(),
                self.provider,
                old.reference().symbol().clone(),
            )
        };
        let identity = record.identity().cloned();
        let resolution = record.resolution();
        let members = record.contributions();
        let accepted = if let [member] = members {
            SymbolRecord::singleton(self.index, identity, resolution, key(member))
        } else {
            SymbolRecord::new(
                self.index,
                identity,
                resolution,
                members.iter().map(key).collect(),
            )
        };
        // Only revisions have changed. The validated identity, resolution and
        // nonempty member list are the same as those of the original record.
        accepted.expect("rebinding a checked normalized record preserves its validity")
    }

    fn current(&self) -> Vec<SymbolRecord> {
        let mut records = Vec::with_capacity(self.runs.last().map_or(0, |run| run.end));
        let mut start = 0;
        for run in &self.runs {
            records.extend(
                self.segments[run.segment][run.first..run.first + (run.end - start)]
                    .iter()
                    .map(|row| self.rebind(row)),
            );
            start = run.end;
        }
        records
    }

    /// Drops the layers no run reads and renumbers the runs over those that remain.
    fn drop_unread_layers(&mut self) {
        let mut read = vec![false; self.segments.len()];
        read[0] = true;
        for run in &self.runs {
            read[run.segment] = true;
        }
        let mut renumbered = Vec::with_capacity(read.len());
        let mut next = 0;
        for &held in &read {
            renumbered.push(next);
            next += usize::from(held);
        }
        let mut segment = 0;
        self.segments.retain(|_| {
            let keep = read[segment];
            segment += 1;
            keep
        });
        for run in &mut self.runs {
            run.segment = renumbered[run.segment];
        }
    }

    /// Copies the records every layer still holds into one layer, in position order.
    fn fold_layers(&mut self) {
        let mut layer = Vec::new();
        let mut start = 0;
        for run in &mut self.runs {
            if run.segment != 0 {
                let rows = &self.segments[run.segment][run.first..run.first + (run.end - start)];
                run.first = layer.len();
                run.segment = 1;
                layer.extend_from_slice(rows);
            }
            start = run.end;
        }
        self.segments.truncate(1);
        self.segments.push(Arc::new(layer));
    }
}

impl Records {
    pub(super) fn dense(records: Vec<SymbolRecord>) -> Self {
        Self::Dense(Arc::new(records))
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Dense(rows) => rows.len(),
            Self::Carried(set) => set.runs.last().map_or(0, |run| run.end),
        }
    }

    /// Local keys on this internal record can name a previous provider revision.
    pub(super) fn template(&self, position: usize) -> Option<&SymbolRecord> {
        #[cfg(test)]
        count_read(1);
        match self {
            Self::Dense(rows) => rows.get(position),
            Self::Carried(set) => set.template(position),
        }
    }

    pub(super) fn at(&self, position: usize) -> Option<Cow<'_, SymbolRecord>> {
        #[cfg(test)]
        count_read(1);
        match self {
            Self::Dense(rows) => rows.get(position).map(Cow::Borrowed),
            Self::Carried(set) => {
                if let Some(rows) = set.materialized.get() {
                    rows.get(position).map(Cow::Borrowed)
                } else {
                    set.template(position)
                        .map(|old| Cow::Owned(set.rebind(old)))
                }
            }
        }
    }

    /// The segments this layout reads, each shared with every layout that reads it: the
    /// root, then the added layers, oldest first.
    pub(super) fn segments(&self) -> &[Arc<Vec<SymbolRecord>>] {
        match self {
            Self::Dense(root) => std::slice::from_ref(root),
            Self::Carried(set) => &set.segments,
        }
    }

    /// Current position of the record at `offset` in segment `segment`, absent when this
    /// layout dropped it.
    pub(super) fn position_of(&self, segment: usize, offset: usize) -> Option<usize> {
        match self {
            Self::Dense(rows) => (segment == 0 && offset < rows.len()).then_some(offset),
            Self::Carried(set) => {
                let mut start = 0;
                for run in &set.runs {
                    let held = run.first..run.first + (run.end - start);
                    if run.segment == segment && held.contains(&offset) {
                        return Some(start + (offset - run.first));
                    }
                    start = run.end;
                }
                None
            }
        }
    }

    pub(super) fn as_slice(&self) -> &[SymbolRecord] {
        #[cfg(test)]
        count_read(self.len());
        match self {
            Self::Dense(rows) => rows,
            Self::Carried(set) => set.materialized.get_or_init(|| set.current()),
        }
    }

    #[cfg(test)]
    pub(super) fn borrowed_layout(&self) -> bool {
        matches!(self, Self::Carried(set) if set.materialized.get().is_none())
    }

    pub(super) fn retained<T: GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let mut total = 0_usize;
        for segment in self.segments() {
            let (bytes, next) = rift_protocol::retained_arc_material(
                segment,
                tracker,
                rift_protocol::retained_vector_material,
            );
            total = total.saturating_add(bytes);
            tracker = next;
        }
        let Self::Carried(set) = self else {
            return (total, tracker);
        };
        let (current, tracker) = if let Some(rows) = set.materialized.get() {
            rift_protocol::retained_vector_material(rows, tracker)
        } else {
            (0, tracker)
        };
        let runs = set
            .runs
            .capacity()
            .saturating_mul(std::mem::size_of::<Run>());
        (total.saturating_add(current).saturating_add(runs), tracker)
    }
}

pub(super) struct Builder<'a> {
    previous: &'a Records,
    records: Carried,
    /// Records this publication added, the layer it appends on finish.
    added: Vec<SymbolRecord>,
    retained: usize,
    len: usize,
}

impl<'a> Builder<'a> {
    pub(super) fn new(
        previous: &'a Records,
        index: IndexRevision,
        provider: ProviderRevision,
    ) -> Self {
        Self {
            previous,
            records: Carried {
                segments: previous.segments().to_vec(),
                runs: Vec::new(),
                index,
                provider,
                materialized: OnceLock::new(),
            },
            added: Vec::new(),
            retained: 0,
            len: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    fn push(&mut self, segment: usize, position: usize) {
        let start = self.len;
        self.len += 1;
        let runs = &mut self.records.runs;
        let last_start = runs.len().checked_sub(2).map_or(0, |i| runs[i].end);
        if let Some(last) = runs.last_mut()
            && last.segment == segment
            && last.first + (start - last_start) == position
        {
            last.end = self.len;
        } else {
            runs.push(Run {
                end: self.len,
                first: position,
                segment,
            });
        }
    }

    pub(super) fn carry(&mut self, position: usize) -> Option<()> {
        let (segment, offset) = match self.previous {
            Records::Dense(rows) => {
                rows.get(position)?;
                (0, position)
            }
            Records::Carried(prior) => prior.locate(position)?,
        };
        self.push(segment, offset);
        if segment == 0 {
            self.retained += 1;
        }
        Some(())
    }

    pub(super) fn add(&mut self, record: SymbolRecord) {
        let segment = self.records.segments.len();
        self.push(segment, self.added.len());
        self.added.push(record);
    }

    pub(super) fn finish(mut self) -> Records {
        // Superseded roots and fragmented lookups must remain bounded across edits.
        const RUNS_MAX: usize = 4096;
        if !self.added.is_empty() {
            self.records
                .segments
                .push(Arc::new(std::mem::take(&mut self.added)));
        }
        if self.records.runs.len() > RUNS_MAX
            || self.retained.saturating_mul(2) < self.records.segments[0].len().max(self.len)
            || self.retained == 0
        {
            return Records::dense(self.records.current());
        }
        self.records.drop_unread_layers();
        if self.records.segments.len() > LAYERS_MAX + 1 {
            self.records.fold_layers();
        }
        Records::Carried(self.records)
    }
}

#[cfg(test)]
mod tests {
    use super::{Builder, Records};
    use rift_core::{
        ContributionKey, IndexRevision, ProviderId, ProviderRevision, ProviderSymbolId,
        SymbolRecord, SymbolResolution,
    };

    fn key(revision: u64, name: &str) -> ContributionKey {
        ContributionKey::new(
            ProviderId::new("syntax").expect("provider"),
            provider(revision),
            ProviderSymbolId::new(name).expect("name"),
        )
    }
    fn provider(revision: u64) -> ProviderRevision {
        ProviderRevision::new(revision).expect("revision")
    }
    fn index(revision: u64) -> IndexRevision {
        IndexRevision::new(revision).expect("revision")
    }
    fn single(revision: u64, name: &str) -> SymbolRecord {
        SymbolRecord::singleton(
            index(revision),
            None,
            SymbolResolution::Unresolved,
            key(revision, name),
        )
        .expect("singleton")
    }

    #[test]
    fn carried_groups_rebind_every_member_and_fold_when_root_coverage_falls() {
        let grouped = SymbolRecord::new(
            index(1),
            None,
            SymbolResolution::Unresolved,
            vec![key(1, "a"), key(1, "b")],
        )
        .expect("grouped");
        let root = Records::dense(vec![grouped, single(1, "c"), single(1, "d")]);
        let mut next = Builder::new(&root, index(2), provider(2));
        assert!(next.carry(0).is_some());
        next.add(single(2, "x"));
        assert!(next.carry(2).is_some());
        let next = next.finish();
        assert!(next.borrowed_layout());
        assert!(std::sync::Arc::ptr_eq(
            &next.segments()[0],
            &root.segments()[0]
        ));
        assert_eq!(next.segments().len(), 2);
        assert_eq!(next.segments()[1].len(), 1);
        assert_eq!(
            [next.position_of(0, 0), next.position_of(1, 0)],
            [Some(0), Some(1)]
        );
        assert_eq!(next.position_of(0, 2), Some(2));
        assert_eq!(next.position_of(0, 1), None);
        assert_eq!(root.position_of(0, 1), Some(1));
        assert_eq!(root.position_of(1, 0), None);
        assert_eq!(
            next.at(0).expect("group").contributions(),
            [key(2, "a"), key(2, "b")]
        );
        let mut after = Builder::new(&next, index(3), provider(3));
        assert!(after.carry(0).is_some());
        assert!(after.carry(1).is_some());
        assert!(after.carry(2).is_some());
        let after = after.finish();
        assert!(after.borrowed_layout());
        assert_eq!(
            after.at(1).expect("old exception").contributions(),
            [key(3, "x")]
        );
        let mut replaced = Builder::new(&after, index(4), provider(4));
        assert!(replaced.carry(1).is_some());
        replaced.add(single(4, "other"));
        let replaced = replaced.finish();
        assert!(matches!(replaced, Records::Dense(_)));
        assert_eq!(replaced.as_slice()[0].contributions(), [key(4, "x")]);
        let mut appended = Builder::new(&root, index(5), provider(5));
        for i in 0..3 {
            assert!(appended.carry(i).is_some());
        }
        for i in 0..4 {
            appended.add(single(5, &format!("new{i}")));
        }
        assert!(matches!(appended.finish(), Records::Dense(_)));
        assert_eq!(
            root.as_slice()[0].contributions(),
            [key(1, "a"), key(1, "b")]
        );
    }

    #[test]
    fn each_publication_adds_one_layer_of_its_own_records_and_shares_earlier_ones() {
        let root = Records::dense((0..40).map(|i| single(1, &format!("r{i}"))).collect());
        let mut held = root;
        let mut revision = 2;
        let mut layers = Vec::new();
        for _ in 0..super::LAYERS_MAX {
            let mut next = Builder::new(&held, index(revision), provider(revision));
            for position in 0..held.len() {
                assert!(next.carry(position).is_some());
            }
            next.add(single(revision, &format!("added{revision}")));
            let next = next.finish();
            assert!(next.borrowed_layout());
            let segments = next.segments();
            assert_eq!(segments.len(), layers.len() + 2);
            assert!(std::sync::Arc::ptr_eq(&segments[0], &held.segments()[0]));
            for (carried, layer) in segments[1..].iter().zip(&layers) {
                assert!(std::sync::Arc::ptr_eq(carried, layer));
            }
            assert_eq!(segments.last().map(|layer| layer.len()), Some(1));
            layers.push(std::sync::Arc::clone(segments.last().expect("own layer")));
            held = next;
            revision += 1;
        }
        let mut dropped = Builder::new(&held, index(revision), provider(revision));
        for position in 0..41 {
            assert!(dropped.carry(position).is_some());
        }
        let dropped = dropped.finish();
        assert_eq!(dropped.segments().len(), 2, "unread layers are dropped");
        assert!(std::sync::Arc::ptr_eq(&dropped.segments()[1], &layers[0]));
        let mut folded = Builder::new(&held, index(revision), provider(revision));
        for position in 0..held.len() {
            assert!(folded.carry(position).is_some());
        }
        folded.add(single(revision, "last"));
        let folded = folded.finish();
        assert_eq!(
            folded.segments().len(),
            2,
            "past the bound the layers fold into one"
        );
        assert_eq!(folded.segments()[1].len(), super::LAYERS_MAX + 1);
        assert_eq!(folded.len(), 40 + super::LAYERS_MAX + 1);
        assert_eq!(
            folded
                .at(40 + super::LAYERS_MAX)
                .expect("last")
                .contributions(),
            [key(revision, "last")]
        );
        assert_eq!(
            folded.at(40).expect("first added").contributions(),
            [key(revision, "added2")]
        );
    }
}
