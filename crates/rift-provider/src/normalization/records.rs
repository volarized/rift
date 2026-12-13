//! Carries normalized membership from an admitted syntax publication. Only the
//! revisioned record keys change when a checked group survives in the new graph.

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use get_size2::GetSizeTracker;
use rift_core::{ContributionKey, IndexRevision, ProviderRevision, SymbolRecord};

#[derive(Debug)]
pub(super) enum Records {
    Dense(Arc<Vec<SymbolRecord>>),
    Carried(Carried),
}

#[derive(Debug)]
pub(super) struct Carried {
    root: Arc<Vec<SymbolRecord>>,
    added: Vec<SymbolRecord>,
    runs: Vec<Run>,
    index: IndexRevision,
    provider: ProviderRevision,
    materialized: OnceLock<Vec<SymbolRecord>>,
}

#[derive(Clone, Copy, Debug)]
struct Run {
    /// Exclusive position at the end of the run in the current graph.
    end: usize,
    /// First position within the corresponding backing store.
    first: usize,
    root: bool,
}

impl Carried {
    fn locate(&self, position: usize) -> Option<(bool, usize)> {
        let i = self.runs.partition_point(|run| run.end <= position);
        let run = self.runs.get(i)?;
        let start = if i == 0 { 0 } else { self.runs[i - 1].end };
        Some((run.root, run.first + (position - start)))
    }

    fn template(&self, position: usize) -> Option<&SymbolRecord> {
        let (root, offset) = self.locate(position)?;
        if root {
            self.root.get(offset)
        } else {
            self.added.get(offset)
        }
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
            let rows = if run.root {
                &self.root[..]
            } else {
                &self.added
            };
            records.extend(
                rows[run.first..run.first + (run.end - start)]
                    .iter()
                    .map(|row| self.rebind(row)),
            );
            start = run.end;
        }
        records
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
        match self {
            Self::Dense(rows) => rows.get(position),
            Self::Carried(set) => set.template(position),
        }
    }

    pub(super) fn at(&self, position: usize) -> Option<Cow<'_, SymbolRecord>> {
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

    /// The root shared with every layout that carries it, and the records added after it.
    pub(super) fn segments(&self) -> (&Arc<Vec<SymbolRecord>>, &[SymbolRecord]) {
        match self {
            Self::Dense(rows) => (rows, &[]),
            Self::Carried(set) => (&set.root, &set.added),
        }
    }

    /// Current position of the root or added record at `offset`, absent when this layout
    /// dropped it.
    pub(super) fn position_of(&self, root: bool, offset: usize) -> Option<usize> {
        match self {
            Self::Dense(rows) => (root && offset < rows.len()).then_some(offset),
            Self::Carried(set) => {
                let mut start = 0;
                for run in &set.runs {
                    let held = run.first..run.first + (run.end - start);
                    if run.root == root && held.contains(&offset) {
                        return Some(start + (offset - run.first));
                    }
                    start = run.end;
                }
                None
            }
        }
    }

    pub(super) fn as_slice(&self) -> &[SymbolRecord] {
        match self {
            Self::Dense(rows) => rows,
            Self::Carried(set) => set.materialized.get_or_init(|| set.current()),
        }
    }

    #[cfg(test)]
    pub(super) fn borrowed_layout(&self) -> bool {
        matches!(self, Self::Carried(set) if set.materialized.get().is_none())
    }

    pub(super) fn retained<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let root = match self {
            Self::Dense(root) => root,
            Self::Carried(set) => &set.root,
        };
        let (base, tracker) = rift_protocol::retained_arc_material(
            root,
            tracker,
            rift_protocol::retained_vector_material,
        );
        let Self::Carried(set) = self else {
            return (base, tracker);
        };
        let (added, tracker) = rift_protocol::retained_vector_material(&set.added, tracker);
        let (current, tracker) = if let Some(rows) = set.materialized.get() {
            rift_protocol::retained_vector_material(rows, tracker)
        } else {
            (0, tracker)
        };
        let runs = set
            .runs
            .capacity()
            .saturating_mul(std::mem::size_of::<Run>());
        (
            base.saturating_add(added)
                .saturating_add(current)
                .saturating_add(runs),
            tracker,
        )
    }
}

pub(super) struct Builder<'a> {
    previous: &'a Records,
    records: Carried,
    retained: usize,
    len: usize,
}

impl<'a> Builder<'a> {
    pub(super) fn new(
        previous: &'a Records,
        index: IndexRevision,
        provider: ProviderRevision,
    ) -> Self {
        let root = match previous {
            Records::Dense(root) => Arc::clone(root),
            Records::Carried(set) => Arc::clone(&set.root),
        };
        Self {
            previous,
            records: Carried {
                root,
                added: Vec::new(),
                runs: Vec::new(),
                index,
                provider,
                materialized: OnceLock::new(),
            },
            retained: 0,
            len: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    fn push(&mut self, root: bool, position: usize) {
        let start = self.len;
        self.len += 1;
        let runs = &mut self.records.runs;
        let last_start = runs.len().checked_sub(2).map_or(0, |i| runs[i].end);
        if let Some(last) = runs.last_mut()
            && last.root == root
            && last.first + (start - last_start) == position
        {
            last.end = self.len;
        } else {
            runs.push(Run {
                end: self.len,
                first: position,
                root,
            });
        }
    }

    pub(super) fn carry(&mut self, position: usize) -> Option<()> {
        let (root, offset) = match self.previous {
            Records::Dense(rows) => {
                rows.get(position)?;
                (true, position)
            }
            Records::Carried(prior) => prior.locate(position)?,
        };
        if root {
            self.push(true, offset);
            self.retained += 1;
        } else {
            // Carry a changed row into this snapshot without retaining an intermediate layout.
            self.add(self.previous.template(position)?.clone());
        }
        Some(())
    }

    pub(super) fn add(&mut self, record: SymbolRecord) {
        self.push(false, self.records.added.len());
        self.records.added.push(record);
    }

    pub(super) fn finish(self) -> Records {
        // Superseded roots and fragmented lookups must remain bounded across edits.
        const RUNS_MAX: usize = 4096;
        if self.records.runs.len() > RUNS_MAX
            || self.retained.saturating_mul(2) < self.records.root.len().max(self.len)
            || self.retained == 0
        {
            Records::dense(self.records.current())
        } else {
            Records::Carried(self.records)
        }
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
        assert!(std::sync::Arc::ptr_eq(next.segments().0, root.segments().0));
        assert_eq!(next.segments().1.len(), 1);
        assert_eq!(
            [next.position_of(true, 0), next.position_of(false, 0)],
            [Some(0), Some(1)]
        );
        assert_eq!(next.position_of(true, 2), Some(2));
        assert_eq!(next.position_of(true, 1), None);
        assert_eq!(root.position_of(true, 1), Some(1));
        assert_eq!(root.position_of(false, 0), None);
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
}
