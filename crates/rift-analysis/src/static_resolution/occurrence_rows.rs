//! Stores primary file occurrences in ordered chunks, followed by the writable tail.

mod usage_order;
pub(crate) use usage_order::UsageOrder;

use std::fmt;
use std::iter::Flatten;
use std::ops::{Index, Range};
use std::slice;
use std::sync::Arc;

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

#[derive(Default)]
pub(crate) struct OccurrenceRows {
    chunks: Vec<Chunk>,
    sealed_len: usize,
    open: Vec<StaticOccurrence>,
}

struct Chunk {
    start: usize,
    rows: PrimaryRows,
}

impl OccurrenceRows {
    pub(crate) fn len(&self) -> usize {
        self.sealed_len + self.open.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn push(&mut self, row: StaticOccurrence) {
        self.open.push(row);
    }

    pub(super) fn unsealed(&self) -> &[StaticOccurrence] {
        assert!(self.chunks.is_empty(), "local pass has no sealed rows");
        &self.open
    }

    pub(super) fn append(&mut self, rows: &mut Vec<StaticOccurrence>) {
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

    #[cfg(test)]
    pub(super) fn truncate_tail_at(&mut self, position: usize) {
        assert!(position >= self.sealed_len);
        self.open.truncate(position - self.sealed_len);
    }

    pub(crate) fn seal(&mut self) -> Option<&mut PrimaryRows> {
        if self.open.is_empty() {
            return None;
        }
        let rows = Arc::new(std::mem::take(&mut self.open));
        Some(self.append_chunk(rows))
    }

    pub(crate) fn append_chunk(&mut self, rows: PrimaryRows) -> &mut PrimaryRows {
        assert!(
            self.open.is_empty() && !rows.is_empty(),
            "sealed primary precedes the tail"
        );
        let start = self.sealed_len;
        self.sealed_len += rows.len();
        self.chunks.push(Chunk { start, rows });
        &mut self.chunks.last_mut().expect("appended chunk").rows
    }

    pub(crate) fn range(&self, range: Range<usize>) -> OccurrenceRange<'_> {
        assert!(range.start <= range.end && range.end <= self.len());
        OccurrenceRange {
            rows: self,
            start: range.start,
            end: range.end,
        }
    }

    pub(crate) fn iter(&self) -> OccurrenceIter<'_> {
        self.range(0..self.len()).iter()
    }

    pub(crate) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
        measure: impl Fn(&StaticOccurrence, T) -> (usize, T),
    ) -> (usize, T) {
        let rows = |rows: &Vec<StaticOccurrence>, tracker| {
            let slots = rows
                .capacity()
                .saturating_mul(std::mem::size_of::<StaticOccurrence>());
            rows.iter().fold((slots, tracker), |(bytes, tracker), row| {
                let (row, tracker) = measure(row, tracker);
                (bytes.saturating_add(row), tracker)
            })
        };
        let (open, tracker) = rows(&self.open, tracker);
        let directory = self
            .chunks
            .capacity()
            .saturating_mul(std::mem::size_of::<Chunk>());
        self.chunks.iter().fold(
            (open.saturating_add(directory), tracker),
            |(bytes, tracker), chunk| {
                let (chunk, tracker) = retained_arc_material(&chunk.rows, tracker, rows);
                (bytes.saturating_add(chunk), tracker)
            },
        )
    }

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

    /// Compacts rows without a replay owner after they have contributed their edges.
    pub(crate) fn retain_usages(
        &mut self,
        anchored: impl Fn(usize) -> bool,
        keep: impl Fn(&StaticOccurrence) -> bool,
    ) {
        let mut start = 0;
        self.chunks.retain_mut(|chunk| {
            if !anchored(Arc::as_ptr(&chunk.rows).addr()) {
                if let Some(rows) = Arc::get_mut(&mut chunk.rows) {
                    rows.retain(&keep);
                    shrink_spare(rows);
                } else if chunk.rows.iter().any(|row| !keep(row)) {
                    let rows = Arc::make_mut(&mut chunk.rows);
                    rows.retain(&keep);
                    shrink_spare(rows);
                }
            }
            chunk.start = start;
            start += chunk.rows.len();
            !chunk.rows.is_empty()
        });
        self.sealed_len = start;
        self.open.retain(keep);
        shrink_spare(&mut self.open);
    }
}

pub(super) fn shrink_spare(rows: &mut Vec<StaticOccurrence>) {
    if rows.capacity() - rows.len() > rows.len() / 8 {
        rows.shrink_to_fit();
    }
}

impl From<Vec<StaticOccurrence>> for OccurrenceRows {
    fn from(open: Vec<StaticOccurrence>) -> Self {
        Self {
            open,
            ..Self::default()
        }
    }
}

impl Extend<StaticOccurrence> for OccurrenceRows {
    fn extend<I: IntoIterator<Item = StaticOccurrence>>(&mut self, rows: I) {
        self.open.extend(rows);
    }
}

impl Index<usize> for OccurrenceRows {
    type Output = StaticOccurrence;

    fn index(&self, position: usize) -> &Self::Output {
        if position >= self.sealed_len {
            return &self.open[position - self.sealed_len];
        }
        let chunk = &self.chunks[self.chunks.partition_point(|chunk| chunk.start <= position) - 1];
        &chunk.rows[position - chunk.start]
    }
}

impl fmt::Debug for OccurrenceRows {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(self).finish()
    }
}

pub(crate) type OccurrenceIter<'rows> = Flatten<OccurrenceSlices<'rows>>;

impl<'rows> IntoIterator for &'rows OccurrenceRows {
    type Item = &'rows StaticOccurrence;
    type IntoIter = OccurrenceIter<'rows>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct OccurrenceRange<'rows> {
    rows: &'rows OccurrenceRows,
    start: usize,
    end: usize,
}

impl<'rows> OccurrenceRange<'rows> {
    pub(crate) fn len(self) -> usize {
        self.end - self.start
    }

    pub(crate) fn is_empty(self) -> bool {
        self.start == self.end
    }

    #[cfg(feature = "parallel")]
    pub(crate) fn subrange(self, range: Range<usize>) -> Self {
        assert!(range.start <= range.end && range.end <= self.len());
        Self {
            start: self.start + range.start,
            end: self.start + range.end,
            ..self
        }
    }

    pub(crate) fn slices(self) -> OccurrenceSlices<'rows> {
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

    /// A complete sealed allocation has a stable primary-row identity. Clipped and open
    /// slices are visited normally.
    pub(crate) fn parts(
        self,
    ) -> impl Iterator<
        Item = (
            Option<&'rows Arc<Vec<StaticOccurrence>>>,
            &'rows [StaticOccurrence],
        ),
    > {
        let mut slices = self.slices();
        std::iter::from_fn(move || {
            if let Some(chunk) = slices.chunks.next() {
                let rows = slices.clip(chunk);
                return Some((
                    (rows.len() == chunk.rows.len()).then_some(&chunk.rows),
                    rows,
                ));
            }
            slices.open.take().map(|rows| (None, rows))
        })
    }

    pub(crate) fn iter(self) -> OccurrenceIter<'rows> {
        self.slices().flatten()
    }
}

pub(crate) struct OccurrenceSlices<'rows> {
    chunks: slice::Iter<'rows, Chunk>,
    open: Option<&'rows [StaticOccurrence]>,
    start: usize,
    end: usize,
}

impl<'rows> OccurrenceSlices<'rows> {
    fn clip(&self, chunk: &'rows Chunk) -> &'rows [StaticOccurrence] {
        let start = self.start.saturating_sub(chunk.start);
        let end = (self.end - chunk.start).min(chunk.rows.len());
        &chunk.rows[start..end]
    }
}

impl<'rows> Iterator for OccurrenceSlices<'rows> {
    type Item = &'rows [StaticOccurrence];

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(chunk) = self.chunks.next() {
            return Some(self.clip(chunk));
        }
        self.open.take()
    }
}

impl DoubleEndedIterator for OccurrenceSlices<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.open
            .take()
            .or_else(|| self.chunks.next_back().map(|chunk| self.clip(chunk)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::{
        DeclarationBinding, FileDigest, ProjectPath, ReferenceRole, SourceRange, SourceUnitId,
    };
    use rift_protocol::identity::SymbolFqdn;
    use rift_protocol::read::EdgeKind;
    use rift_provider::NormalizedTarget;
    use rift_syntax::ByteRange;

    use super::{OccurrenceRows, StaticOccurrence, hidden_usage_charge};

    pub(super) fn occurrence(start: u64) -> StaticOccurrence {
        let path = ProjectPath::new("file.ts").expect("test path");
        let unit = SourceUnitId::for_project(&path).expect("test unit");
        let end = start + 1;
        StaticOccurrence {
            binding: DeclarationBinding::new(
                unit,
                SourceRange::new(start, end).expect("test span"),
            ),
            target: NormalizedTarget::Symbol(
                SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/file.ts#run")
                    .expect("target"),
            ),
            target_binding: None,
            source_identity: FileDigest::of(b"contents"),
            callee_range: ByteRange { start, end },
            role: ReferenceRole::Read,
            edge_from: None,
            edge_kind: None,
        }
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
            after.chunks.capacity() * std::mem::size_of::<super::Chunk>()
        );
        assert!(first >= second + std::mem::size_of::<StaticOccurrence>());
    }

    #[test]
    fn only_the_current_primary_witness_keeps_edge_only_rows_hidden() {
        let mut edge_only = occurrence(0);
        edge_only.edge_kind = Some(EdgeKind::Contains);
        let mut rows = OccurrenceRows::default();
        rows.push(edge_only);
        rows.push(occurrence(1));
        let primary = rows.seal().expect("mixed primary rows");
        let address = Arc::as_ptr(primary).addr();
        let prior = Arc::downgrade(primary);
        let (hidden, charge) = hidden_usage_charge(primary);
        assert_eq!(hidden, 1);
        assert!(charge >= std::mem::size_of::<StaticOccurrence>());

        rows.retain_usages(|value| value == address, StaticOccurrence::is_usage);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.iter().filter(|row| row.is_usage()).count(), 1);
        assert!(prior.upgrade().is_some());

        rows.retain_usages(|_| false, StaticOccurrence::is_usage);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_usage());
        assert!(prior.upgrade().is_none());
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

        let borrowed = Arc::clone(&rows.chunks[1].rows);
        rows.retain_usages(|_| false, |row| !matches!(start(row), 0 | 1 | 6));
        assert_eq!(observed(&rows), [2, 3, 4, 5]);
        assert!(Arc::ptr_eq(&rows.chunks[0].rows, &borrowed));
        assert_eq!(rows[3].binding.range().start(), 5);
        assert_eq!(
            rows.range(1..4).iter().map(start).collect::<Vec<_>>(),
            [3, 4, 5]
        );
    }
}
