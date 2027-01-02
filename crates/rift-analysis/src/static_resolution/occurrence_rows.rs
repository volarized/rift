//! Stores occurrences in ordered chunks that publications share, followed by the writable
//! tail.

mod usage_order;
pub(crate) use usage_order::UsageOrder;

use std::fmt;
use std::iter::Flatten;
use std::ops::{Index, Range};
use std::slice;
use std::sync::{Arc, OnceLock};

use get_size2::{GetSize, GetSizeTracker, StandardTracker};
use rift_protocol::read::EdgeKind;
use rift_protocol::retained_arc_material;
use rift_provider::NormalizedTarget;

use super::StaticOccurrence;

pub(super) type PrimaryRows = Arc<Vec<StaticOccurrence>>;
pub(super) const PRIMARY_ROWS_HEADER: usize =
    std::mem::size_of::<Vec<StaticOccurrence>>() + 2 * std::mem::size_of::<usize>();

impl StaticOccurrence {
    pub(crate) fn is_usage(&self) -> bool {
        !matches!(
            self.edge_kind,
            Some(EdgeKind::Contains | EdgeKind::Overrides)
        )
    }

    /// The place of the token that names the target. A later pass can state a use again.
    pub(crate) const fn place(&self) -> (&rift_core::SourceUnitId, u64, u64) {
        (
            self.binding.unit(),
            self.callee_range.start,
            self.callee_range.end,
        )
    }

    pub(crate) fn retained_heap<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (binding, tracker) = self.binding.get_heap_size_with_tracker(tracker);
        let (target_binding, tracker) = self.target_binding.get_heap_size_with_tracker(tracker);
        let (target, tracker) = match &self.target {
            NormalizedTarget::Symbol(symbol) => symbol.get_heap_size_with_tracker(tracker),
            NormalizedTarget::Contribution(reference) => {
                reference.get_heap_size_with_tracker(tracker)
            }
        };
        let (from, tracker) = self.edge_from.get_heap_size_with_tracker(tracker);
        (
            binding
                .saturating_add(target_binding)
                .saturating_add(target)
                .saturating_add(from),
            tracker,
        )
    }
}

impl super::ExternalOccurrence {
    pub(crate) fn retained_heap<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (source, tracker) = self.binding.get_heap_size_with_tracker(tracker);
        let (identity, tracker) = self.source_identity.get_heap_size_with_tracker(tracker);
        let (target, tracker) = self.target.get_heap_size_with_tracker(tracker);
        let (owner, tracker) = self.target_owner.get_heap_size_with_tracker(tracker);
        let (binding, tracker) = self.target_binding.get_heap_size_with_tracker(tracker);
        let (revision, tracker) = self.target_revision.get_heap_size_with_tracker(tracker);
        let (from, tracker) = self.edge_from.get_heap_size_with_tracker(tracker);
        let bytes = [source, identity, target, owner, binding, revision, from];
        (bytes.into_iter().fold(0, usize::saturating_add), tracker)
    }
}

pub(super) fn hidden_usage_charge(rows: &Vec<StaticOccurrence>) -> (usize, usize) {
    let hidden = rows.iter().filter(|row| !row.is_usage()).count();
    if hidden == 0 {
        return (0, 0);
    }
    // Usage rows remain in every publication. Track their allocations before
    // charging edge-only rows. The identity accounting still includes headers.
    let mut tracker = StandardTracker::new();
    for row in rows.iter().filter(|row| row.is_usage()) {
        let _ = row.retained_heap(&mut tracker);
    }
    let inline = std::mem::size_of::<StaticOccurrence>();
    let spare = rows.capacity() - rows.len();
    let bytes = rows.iter().filter(|row| !row.is_usage()).fold(
        hidden.saturating_add(spare).saturating_mul(inline),
        |bytes, row| bytes.saturating_add(row.retained_heap(&mut tracker).0),
    );
    (hidden, bytes)
}

pub(crate) struct OccurrenceRows<T = StaticOccurrence> {
    chunks: Vec<Chunk<T>>,
    sealed_len: usize,
    open: Vec<T>,
}

struct Chunk<T> {
    start: usize,
    rows: Arc<Vec<T>>,
    /// Checked when building the file directory. A complete chunk can
    /// bring this proof with it, even at another offset in a later batch.
    one_file: OnceLock<bool>,
}

impl<T> Default for OccurrenceRows<T> {
    fn default() -> Self {
        Self {
            chunks: Vec::new(),
            sealed_len: 0,
            open: Vec::new(),
        }
    }
}

impl<T> OccurrenceRows<T> {
    pub(crate) fn len(&self) -> usize {
        self.sealed_len + self.open.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn push(&mut self, row: T) {
        self.open.push(row);
    }

    pub(super) fn unsealed(&self) -> &[T] {
        assert!(self.chunks.is_empty(), "local pass has no sealed rows");
        &self.open
    }

    pub(super) fn into_unsealed(self) -> Vec<T> {
        assert!(self.chunks.is_empty(), "local pass has no sealed rows");
        self.open
    }

    pub(super) fn append(&mut self, rows: &mut Vec<T>) {
        if self.open.is_empty() {
            std::mem::swap(&mut self.open, rows);
        } else {
            self.open.append(rows);
        }
    }

    pub(super) fn append_unsealed(&mut self, rows: &mut Self) {
        assert!(rows.chunks.is_empty(), "local pass has no sealed rows");
        self.append(&mut rows.open);
    }

    /// Takes the rows of a local pass out.
    pub(super) fn take_unsealed(&mut self) -> Vec<T> {
        assert!(self.chunks.is_empty(), "local pass has no sealed rows");
        let mut rows = std::mem::take(&mut self.open);
        rows.shrink_to_fit();
        rows
    }

    #[cfg(test)]
    pub(super) fn truncate_tail_at(&mut self, position: usize) {
        assert!(position >= self.sealed_len);
        self.open.truncate(position - self.sealed_len);
    }

    pub(crate) fn seal(&mut self) -> Option<&mut Arc<Vec<T>>> {
        if self.open.is_empty() {
            return None;
        }
        self.open.shrink_to_fit();
        let rows = Arc::new(std::mem::take(&mut self.open));
        Some(self.append_chunk(rows))
    }

    /// Closes the tail like [`Self::seal`]. When `held` has the same rows, that chunk takes
    /// their place, so that a later publication finds it again.
    pub(super) fn seal_as(&mut self, held: Option<&Arc<Vec<T>>>) {
        let Some(held) = held.filter(|_| !self.open.is_empty()) else {
            self.seal();
            return;
        };
        assert_eq!(held.len(), self.open.len(), "a held copy of the tail");
        self.open.clear();
        self.append_chunk(Arc::clone(held));
    }

    /// Takes the rows from `position` on out of a pass that has no sealed rows.
    pub(super) fn split_tail(&mut self, position: usize) -> Vec<T> {
        assert!(self.chunks.is_empty(), "local pass has no sealed rows");
        self.open.split_off(position)
    }

    /// Adds `rows` as a chunk of their own after the rows so far.
    pub(super) fn append_shared(&mut self, rows: &Arc<Vec<T>>) {
        if rows.is_empty() {
            return;
        }
        self.seal();
        self.append_chunk(Arc::clone(rows));
    }

    pub(crate) fn append_chunk(&mut self, rows: Arc<Vec<T>>) -> &mut Arc<Vec<T>> {
        assert!(
            self.open.is_empty() && !rows.is_empty(),
            "sealed primary precedes the tail"
        );
        let start = self.sealed_len;
        self.sealed_len += rows.len();
        self.chunks.push(Chunk {
            start,
            rows,
            one_file: OnceLock::new(),
        });
        &mut self.chunks.last_mut().expect("appended chunk").rows
    }

    /// Keeps the rows `keep` accepts, in order. Answers, for every earlier position and for
    /// the end, how many rows are kept before it.
    pub(super) fn retain(&mut self, keep: impl Fn(&T) -> bool) -> Vec<usize>
    where
        T: Clone,
    {
        let mut before = Vec::with_capacity(self.len().saturating_add(1));
        let mut kept = 0_usize;
        let mut count = |rows: &[T]| {
            let start = kept;
            for row in rows {
                before.push(kept);
                kept += usize::from(keep(row));
            }
            (start, kept - start)
        };
        let mut chunks = Vec::new();
        for chunk in std::mem::take(&mut self.chunks) {
            let (start, held) = count(&chunk.rows);
            if held == 0 {
                continue;
            }
            let rows = if held == chunk.rows.len() {
                chunk.rows
            } else {
                let rows = chunk.rows.iter().filter(|row| keep(row));
                Arc::new(rows.cloned().collect::<Vec<_>>())
            };
            chunks.push(Chunk {
                start,
                rows,
                one_file: OnceLock::new(),
            });
        }
        let (sealed_len, _) = count(&self.open);
        before.push(kept);
        self.chunks = chunks;
        self.sealed_len = sealed_len;
        self.open.retain(&keep);
        self.open.shrink_to_fit();
        before
    }

    /// Changes selected rows. A chunk without any stays shared with its publication.
    pub(super) fn change(&mut self, selected: impl Fn(&T) -> bool, mut change: impl FnMut(&mut T))
    where
        T: Clone,
    {
        for chunk in &mut self.chunks {
            if let Some(first) = chunk.rows.iter().position(&selected) {
                let _ = chunk.one_file.take();
                let rows = &mut Arc::make_mut(&mut chunk.rows)[first..];
                rows.iter_mut()
                    .filter(|row| selected(row))
                    .for_each(&mut change);
            }
        }
        self.open
            .iter_mut()
            .filter(|row| selected(row))
            .for_each(change);
    }

    /// Cut out the runs of the files left to the base. The file directory
    /// already gives their positions, so no retained row has to be tested.
    pub(super) fn omit(&mut self, mut runs: Vec<Range<usize>>, boundaries: &mut [usize])
    where
        T: Clone,
    {
        if runs.is_empty() {
            return;
        }
        runs.sort_unstable_by_key(|run| run.start);
        let mut kept = Self::default();
        let mut start = 0;
        let mut bounds = boundaries.iter_mut().peekable();
        for run in runs {
            while let Some(bound) = bounds.next_if(|bound| **bound <= run.end) {
                *bound = kept.len() + (*bound).min(run.start) - start;
            }
            kept.append_range(self.range(start..run.start), None);
            start = run.end;
        }
        for bound in bounds {
            *bound = kept.len() + *bound - start;
        }
        kept.append_range(self.range(start..self.len()), None);
        *self = kept;
    }

    /// Reuse every complete chunk that still names the same declarations.
    /// Only a clipped chunk, a changed binding or the open tail needs a copy.
    pub(super) fn append_range(
        &mut self,
        range: OccurrenceRange<'_, T>,
        replacement: super::Replacement<'_, T>,
    ) where
        T: Clone,
    {
        if range.start == range.end {
            return;
        }
        let slices = range.slices();
        let placed = |row: &T| {
            replacement
                .and_then(|place| place(row))
                .unwrap_or_else(|| row.clone())
        };
        for chunk in slices.chunks.as_slice() {
            let rows = slices.clip(chunk);
            if rows.len() == chunk.rows.len()
                && replacement.is_none_or(|place| rows.iter().all(|row| place(row).is_none()))
            {
                self.append_shared(&chunk.rows);
                self.chunks.last_mut().expect("shared chunk").one_file = chunk.one_file.clone();
            } else {
                self.extend(rows.iter().map(&placed));
            }
        }
        if let Some(tail) = slices.open {
            self.extend(tail.iter().map(placed));
        }
    }

    pub(crate) fn range(&self, range: Range<usize>) -> OccurrenceRange<'_, T> {
        assert!(range.start <= range.end && range.end <= self.len());
        OccurrenceRange {
            rows: self,
            start: range.start,
            end: range.end,
        }
    }

    pub(crate) fn iter(&self) -> OccurrenceIter<'_, T> {
        self.range(0..self.len()).iter()
    }

    pub(crate) fn retained_size<S: GetSizeTracker>(
        &self,
        tracker: S,
        measure: impl Fn(&T, S) -> (usize, S),
    ) -> (usize, S) {
        let rows = |rows: &Vec<T>, tracker| {
            let slots = rows.capacity().saturating_mul(std::mem::size_of::<T>());
            rows.iter().fold((slots, tracker), |(bytes, tracker), row| {
                let (row, tracker) = measure(row, tracker);
                (bytes.saturating_add(row), tracker)
            })
        };
        let (open, tracker) = rows(&self.open, tracker);
        let directory = self
            .chunks
            .capacity()
            .saturating_mul(std::mem::size_of::<Chunk<T>>());
        self.chunks.iter().fold(
            (open.saturating_add(directory), tracker),
            |(bytes, tracker), chunk| {
                let (chunk, tracker) = retained_arc_material(&chunk.rows, tracker, rows);
                (bytes.saturating_add(chunk), tracker)
            },
        )
    }
}

impl OccurrenceRows {
    #[cfg(test)]
    pub(crate) fn shares_primary_at(&self, other: &Self, path: &str) -> bool {
        fn at<'a>(rows: &'a OccurrenceRows, path: &str) -> Option<&'a PrimaryRows> {
            rows.chunks
                .iter()
                .find(|chunk| chunk.rows[0].binding.unit().key().as_str() == path)
                .map(|chunk| &chunk.rows)
        }
        at(self, path)
            .zip(at(other, path))
            .is_some_and(|(left, right)| Arc::ptr_eq(left, right))
    }
}

impl<T> From<Vec<T>> for OccurrenceRows<T> {
    fn from(open: Vec<T>) -> Self {
        Self {
            open,
            ..Self::default()
        }
    }
}

impl<T> Extend<T> for OccurrenceRows<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, rows: I) {
        self.open.extend(rows);
    }
}

impl<T> Index<usize> for OccurrenceRows<T> {
    type Output = T;

    fn index(&self, position: usize) -> &Self::Output {
        if position >= self.sealed_len {
            return &self.open[position - self.sealed_len];
        }
        let chunk = &self.chunks[self.chunks.partition_point(|chunk| chunk.start <= position) - 1];
        &chunk.rows[position - chunk.start]
    }
}

impl<T: fmt::Debug> fmt::Debug for OccurrenceRows<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(self).finish()
    }
}

pub(crate) type OccurrenceIter<'rows, T> = Flatten<OccurrenceSlices<'rows, T>>;

impl<'rows, T> IntoIterator for &'rows OccurrenceRows<T> {
    type Item = &'rows T;
    type IntoIter = OccurrenceIter<'rows, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub(crate) struct OccurrenceRange<'rows, T = StaticOccurrence> {
    rows: &'rows OccurrenceRows<T>,
    start: usize,
    end: usize,
}

impl<T> Clone for OccurrenceRange<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for OccurrenceRange<'_, T> {}

impl<'rows, T> OccurrenceRange<'rows, T> {
    #[cfg(test)]
    pub(crate) fn len(self) -> usize {
        self.end - self.start
    }

    /// Positions of these rows among every occurrence.
    pub(crate) const fn positions(self) -> Range<usize> {
        self.start..self.end
    }

    pub(crate) fn slices(self) -> OccurrenceSlices<'rows, T> {
        let first = self
            .rows
            .chunks
            .partition_point(|chunk| chunk.start + chunk.rows.len() <= self.start);
        let rest = &self.rows.chunks[first..];
        let end = rest.partition_point(|chunk| chunk.start < self.end);
        let open = &self.rows.open[self.start.saturating_sub(self.rows.sealed_len)
            ..self.end.saturating_sub(self.rows.sealed_len)];
        OccurrenceSlices {
            chunks: rest[..end].iter(),
            open: (!open.is_empty()).then_some(open),
            start: self.start,
            end: self.end,
        }
    }

    /// Each source unit with the number of consecutive rows it contributes.
    /// The caller supplies the unit of the row's binding, never its target.
    pub(crate) fn file_units(
        self,
        unit: impl Fn(&T) -> &rift_core::SourceUnitId + Copy + 'rows,
    ) -> impl Iterator<Item = (&'rows rift_core::SourceUnitId, usize)> {
        let slices = self.slices();
        let tail = slices.open.map(|rows| (rows, false));
        let chunks = slices.chunks.clone().map(move |chunk| {
            let rows = slices.clip(chunk);
            let one = chunk.one_file.get_or_init(|| {
                let first = unit(&chunk.rows[0]);
                chunk.rows[1..].iter().all(|row| unit(row) == first)
            });
            (rows, *one)
        });
        chunks.chain(tail).flat_map(move |(rows, one)| {
            let width = if one { rows.len().max(1) } else { 1 };
            rows.chunks(width)
                .map(move |run| (unit(&run[0]), run.len()))
        })
    }

    pub(crate) fn iter(self) -> OccurrenceIter<'rows, T> {
        self.slices().flatten()
    }
}

pub(crate) struct OccurrenceSlices<'rows, T> {
    chunks: slice::Iter<'rows, Chunk<T>>,
    open: Option<&'rows [T]>,
    start: usize,
    end: usize,
}

impl<'rows, T> OccurrenceSlices<'rows, T> {
    fn clip(&self, chunk: &'rows Chunk<T>) -> &'rows [T] {
        let start = self.start.saturating_sub(chunk.start);
        let end = (self.end - chunk.start).min(chunk.rows.len());
        &chunk.rows[start..end]
    }
}

impl<'rows, T> Iterator for OccurrenceSlices<'rows, T> {
    type Item = &'rows [T];

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(chunk) = self.chunks.next() {
            return Some(self.clip(chunk));
        }
        self.open.take()
    }
}

impl<T> DoubleEndedIterator for OccurrenceSlices<'_, T> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.open
            .take()
            .or_else(|| self.chunks.next_back().map(|chunk| self.clip(chunk)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::{DeclarationBinding, ProjectPath, ReferenceRole, SourceRange, SourceUnitId};
    use rift_protocol::identity::SymbolAddress;
    use rift_protocol::read::EdgeKind;
    use rift_provider::NormalizedTarget;
    use rift_syntax::ByteRange;

    use super::{OccurrenceRows, StaticOccurrence, hidden_usage_charge};

    pub(super) fn occurrence(start: u64) -> StaticOccurrence {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::occurrence").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("file.ts").expect("test path");
        let unit = SourceUnitId::for_project(&path).expect("test unit");
        let end = start + 1;
        StaticOccurrence {
            binding: DeclarationBinding::new(
                unit,
                SourceRange::new(start, end).expect("test span"),
            ),
            target: NormalizedTarget::Symbol(
                SymbolAddress::parse("rift://symbol/typescript/file.ts#run").expect("target"),
            ),
            target_binding: None,
            source_identity: fixture_file_key_1.clone(),
            callee_range: ByteRange { start, end },
            role: ReferenceRole::Read,
            edge_from: None,
            edge_kind: None,
        }
    }

    #[test]
    fn joining_preserves_own_chunks_and_adjacent_borrowed_chunks() {
        let mut own = OccurrenceRows::from(vec![occurrence(2)]);
        own.seal();
        let mut base = OccurrenceRows::from(vec![occurrence(0)]);
        base.seal();
        base.push(occurrence(1));
        base.seal();
        let (after, starts) = super::super::joined(
            (&own, &[0, 1]),
            (&base, &[0, 2]),
            std::slice::from_ref(&(0..2)),
            |row| row.binding.unit(),
            None,
        );
        assert_eq!(starts, [0, 3]);
        assert_eq!(after.chunks.len(), 3);
        for (original, joined) in base.chunks.iter().chain(&own.chunks).zip(&after.chunks) {
            assert!(Arc::ptr_eq(&original.rows, &joined.rows));
        }
    }

    #[test]
    fn joining_a_complete_unchanged_file_shares_its_rows() {
        let mut base = OccurrenceRows::from(vec![occurrence(0), occurrence(1)]);
        base.seal();
        let (after, starts) = super::super::joined(
            (&OccurrenceRows::default(), &[0, 0]),
            (&base, &[0, 2]),
            std::slice::from_ref(&(0..2)),
            |row| row.binding.unit(),
            None,
        );
        assert_eq!(starts, [0, 2]);
        assert_eq!(after.len(), 2);
        assert!(Arc::ptr_eq(&base.chunks[0].rows, &after.chunks[0].rows));
    }

    #[test]
    fn sealed_occurrences_keep_only_occupied_slots() {
        let mut open = Vec::with_capacity(65);
        open.extend((0..64).map(occurrence));
        let mut rows = OccurrenceRows::from(open);
        let held = rows.seal().expect("sealed chunk");
        assert_eq!(held.len(), 64);
        assert_eq!(held.capacity(), held.len());
        assert_eq!(held[63], occurrence(63));
    }

    #[test]
    fn two_snapshots_count_shared_primary_rows_once() {
        let mut before = OccurrenceRows::default();
        before.push(occurrence(0));
        let rows = before.seal().expect("primary row");
        let mut after = OccurrenceRows::default();
        after.append_chunk(Arc::clone(rows));
        let measure = |_: &StaticOccurrence, tracker| (0, tracker);
        let (first, tracker) = before.retained_size(get_size2::StandardTracker::new(), measure);
        let (second, _) = after.retained_size(tracker, measure);
        assert_eq!(
            second,
            after.chunks.capacity() * std::mem::size_of::<super::Chunk<StaticOccurrence>>()
        );
        assert!(first >= second + std::mem::size_of::<StaticOccurrence>());
    }

    #[test]
    fn edge_only_rows_charge_inline_slots_without_recounting_visible_text() {
        let visible = occurrence(0);
        let mut hidden = visible.clone();
        hidden.edge_kind = Some(EdgeKind::Contains);
        let rows = Vec::from([visible, hidden]);
        let inline = std::mem::size_of::<StaticOccurrence>();
        let slots = 1 + rows.capacity() - rows.len();
        let identity_header = 2 * std::mem::size_of::<usize>();
        assert_eq!(
            hidden_usage_charge(&rows),
            (1, slots * inline + identity_header)
        );
    }

    #[test]
    fn a_reused_chunk_reads_just_one_file_key() {
        let mut rows = OccurrenceRows::from((0..256).map(occurrence).collect::<Vec<_>>());
        rows.seal();
        let reads = std::cell::Cell::new(0);
        let count = |rows: &OccurrenceRows| {
            rows.range(0..rows.len())
                .file_units(|row| {
                    reads.set(reads.get() + 1);
                    row.binding.unit()
                })
                .map(|(_, width)| width)
                .sum::<usize>()
        };
        assert_eq!(count(&rows), 256);
        assert!(reads.replace(0) >= 256);
        let mut later = OccurrenceRows::default();
        later.append_range(rows.range(0..rows.len()), None);
        assert_eq!(count(&later), 256);
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn omitted_runs_update_batch_boundaries_and_keep_untouched_chunks() {
        let mut rows = OccurrenceRows::default();
        let whole = Arc::new(vec![occurrence(0), occurrence(1)]);
        rows.append_chunk(Arc::clone(&whole));
        rows.append_chunk(Arc::new(vec![occurrence(2), occurrence(3)]));
        rows.append_chunk(Arc::new(vec![occurrence(4)]));
        rows.extend([occurrence(5), occurrence(6)]);
        let mut bounds = [0, 1, 2, 3, 4, 5, 6, 7];
        rows.omit(vec![4..6, 2..3], &mut bounds);
        assert_eq!(bounds, [0, 1, 2, 2, 3, 3, 3, 4]);
        let kept = rows
            .iter()
            .map(|row| row.binding.range().start())
            .collect::<Vec<_>>();
        assert_eq!(kept, [0, 1, 3, 6]);
        assert!(Arc::ptr_eq(&rows.chunks[0].rows, &whole));
    }

    #[test]
    fn retained_rows_keep_their_order_and_answer_their_new_positions() {
        let mut rows = OccurrenceRows::default();
        let whole = Arc::new(vec![occurrence(0), occurrence(1)]);
        rows.append_chunk(Arc::clone(&whole));
        rows.append_chunk(Arc::new(vec![occurrence(2), occurrence(3)]));
        rows.append_chunk(Arc::new(vec![occurrence(4)]));
        rows.extend([occurrence(5), occurrence(6)]);
        let start = |row: &StaticOccurrence| row.binding.range().start();

        let before = rows.retain(|row| !matches!(start(row), 2 | 4 | 5));

        assert_eq!(rows.iter().map(start).collect::<Vec<_>>(), [0, 1, 3, 6]);
        assert_eq!(before, [0, 1, 2, 2, 3, 3, 3, 4]);
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows.chunks.len(),
            2,
            "a chunk left without a row is dropped"
        );
        assert!(
            Arc::ptr_eq(&rows.chunks[0].rows, &whole),
            "a chunk kept in full stays shared"
        );
        assert_eq!(start(&rows[2]), 3);
        assert_eq!(start(&rows[3]), 6);
    }

    #[test]
    fn a_held_copy_of_the_tail_stands_for_it() {
        let mut rows = OccurrenceRows::default();
        let first = Arc::new(vec![occurrence(0), occurrence(1)]);
        rows.extend([occurrence(0), occurrence(1)]);
        rows.seal_as(Some(&first));
        rows.push(occurrence(2));
        rows.append_shared(&Arc::new(Vec::new()));
        assert_eq!(rows.open.len(), 1, "no rows close no tail");
        let last = Arc::new(vec![occurrence(3)]);
        rows.append_shared(&last);
        assert!(Arc::ptr_eq(&rows.chunks[0].rows, &first));
        assert!(Arc::ptr_eq(&rows.chunks[2].rows, &last));

        rows.change(
            |row| row.binding.range().start() == 3,
            |row| row.role = ReferenceRole::Write,
        );
        assert!(Arc::ptr_eq(&rows.chunks[0].rows, &first));
        assert_eq!(rows[3].role, ReferenceRole::Write);
        rows.change(|_| true, |row| row.role = ReferenceRole::Write);
        assert!(rows.iter().all(|row| row.role == ReferenceRole::Write));
        assert!(first.iter().all(|row| row.role == ReferenceRole::Read));
        let start = |row: &StaticOccurrence| row.binding.range().start();
        assert_eq!(rows.iter().map(start).collect::<Vec<_>>(), [0, 1, 2, 3]);
    }

    #[test]
    fn ordered_ranges_and_usage_projection_equal_flat_rows() {
        let mut rows = OccurrenceRows::default();
        rows.extend((0..2).map(occurrence));
        let _ = rows.seal();
        rows.extend((2..5).map(occurrence));
        let _ = rows.seal();
        rows.extend((5..7).map(occurrence));
        let start = |occurrence: &StaticOccurrence| occurrence.binding.range().start();
        let observed = |rows: &OccurrenceRows| rows.iter().map(start).collect::<Vec<_>>();
        let flat = (0..7).collect::<Vec<_>>();
        assert_eq!(observed(&rows), flat);
        assert_eq!(
            rows.iter().rev().map(start).collect::<Vec<_>>(),
            [6, 5, 4, 3, 2, 1, 0]
        );
        for low in 0..=flat.len() {
            for high in low..=flat.len() {
                let range = rows.range(low..high);
                assert_eq!(range.len(), high - low);
                assert_eq!(range.iter().map(start).collect::<Vec<_>>(), flat[low..high]);
            }
        }
    }
}
