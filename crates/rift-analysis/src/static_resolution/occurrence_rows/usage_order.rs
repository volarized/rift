//! Canonical usage positions ordered by target, by its owner outside the project and by
//! occurrence order.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};

use get_size2::GetSizeTracker;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_provider::NormalizedTarget;

use super::{OccurrenceRows, PRIMARY_ROWS_HEADER, StaticOccurrence};
use crate::static_resolution::ExternalOccurrence;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    chunk: u32,
    local: u32,
}

impl Position {
    fn row<T>(self, rows: &OccurrenceRows<T>) -> &T {
        let chunk = self.chunk as usize;
        if chunk == rows.chunks.len() {
            &rows.open[self.local as usize]
        } else {
            &rows.chunks[chunk].rows[self.local as usize]
        }
    }
}

/// A row that can be a usage of a declaration.
pub(crate) trait UsageRow {
    /// The declaration a usage names.
    fn usage_target(&self) -> Option<&SymbolAddress>;

    /// The package or runtime the usage takes the declaration from.
    fn usage_owner(&self) -> Option<&SymbolNamespace> {
        None
    }
}

/// What the positions are sorted by: the target, its owner and the position.
type Keyed<'rows, P> = (&'rows SymbolAddress, Option<&'rows SymbolNamespace>, P);

fn keyed<T: UsageRow, P>(row: &T, position: P) -> Option<Keyed<'_, P>> {
    Some((row.usage_target()?, row.usage_owner(), position))
}

impl UsageRow for StaticOccurrence {
    fn usage_target(&self) -> Option<&SymbolAddress> {
        match &self.target {
            NormalizedTarget::Symbol(symbol) if self.is_usage() => Some(symbol),
            _ => None,
        }
    }
}

impl UsageRow for ExternalOccurrence {
    fn usage_target(&self) -> Option<&SymbolAddress> {
        Some(&self.target)
    }

    fn usage_owner(&self) -> Option<&SymbolNamespace> {
        Some(&self.target_owner)
    }
}

#[derive(Debug)]
pub(crate) struct UsageOrder<T = StaticOccurrence> {
    positions: OnceLock<Positions<T>>,
    /// Where the rows of each target start, in target order, and in how many places it is
    /// used: made on the first read.
    counts: OnceLock<Vec<(usize, u64)>>,
}

impl<T> Default for UsageOrder<T> {
    fn default() -> Self {
        Self {
            positions: OnceLock::new(),
            counts: OnceLock::new(),
        }
    }
}

#[derive(Debug)]
enum Positions<T> {
    Flat(Vec<usize>),
    Chunked {
        chunks: Box<[Weak<Vec<T>>]>,
        tail: bool,
        sorted: Vec<Position>,
    },
}

fn sort<T: Ord + Send>(values: &mut [T]) {
    #[cfg(feature = "parallel")]
    {
        use rayon::slice::ParallelSliceMut as _;
        values.par_sort_unstable();
    }
    #[cfg(not(feature = "parallel"))]
    values.sort_unstable();
}

fn keyed_chunk<'rows, T: UsageRow>(
    rows: &'rows [T],
    chunk: usize,
    selected: &mut Vec<Keyed<'rows, Position>>,
) {
    let chunk = u32::try_from(chunk).expect("checked chunk count");
    selected.extend(rows.iter().enumerate().filter_map(|(local, row)| {
        let local = u32::try_from(local).expect("checked chunk length");
        keyed(row, Position { chunk, local })
    }));
}

impl<T: UsageRow> UsageOrder<T> {
    pub(crate) fn build(rows: &OccurrenceRows<T>, previous: Option<&Arc<Self>>) -> Arc<Self> {
        #[cfg(test)]
        {
            use crate::static_resolution::ANSWERING_ROWS;
            ANSWERING_ROWS.set(ANSWERING_ROWS.get() + rows.len());
        }
        if Self::can_chunk(rows)
            && let Some(previous) = previous
            && let Some(Positions::Chunked {
                chunks,
                tail,
                sorted,
            }) = previous.positions.get()
        {
            if !tail
                && rows.open.is_empty()
                && chunks.len() == rows.chunks.len()
                && chunks
                    .iter()
                    .zip(&rows.chunks)
                    .all(|(old, new)| std::ptr::eq(old.as_ptr(), Arc::as_ptr(&new.rows)))
            {
                return Arc::clone(previous);
            }
            if let Some(layout) = Layout::between(chunks, rows) {
                return Self::ready(Self::chunked(rows, layout.update(rows, sorted)));
            }
        }
        Self::ready(Self::sorted(rows))
    }

    fn ready(positions: Positions<T>) -> Arc<Self> {
        Arc::new(Self {
            positions: positions.into(),
            counts: OnceLock::new(),
        })
    }

    fn can_chunk(rows: &OccurrenceRows<T>) -> bool {
        !(usize::BITS < 64
            || rows.chunks.is_empty()
            || u32::try_from(rows.chunks.len()).is_err()
            || u32::try_from(rows.open.len()).is_err()
            || rows
                .chunks
                .iter()
                .any(|chunk| u32::try_from(chunk.rows.len()).is_err()))
    }

    /// Overlays are normally read by source. Build their target order only
    /// on the first read by target, after the overlay chose the rows it keeps.
    fn positions(&self, rows: &OccurrenceRows<T>) -> &Positions<T> {
        self.positions.get_or_init(|| Self::sorted(rows))
    }

    fn sorted(rows: &OccurrenceRows<T>) -> Positions<T> {
        if !Self::can_chunk(rows) {
            let mut sorted = rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| keyed(row, i))
                .collect::<Vec<_>>();
            sort(&mut sorted);
            return Positions::Flat(sorted.into_iter().map(|(.., position)| position).collect());
        }
        let mut sorted = Vec::new();
        for (ordinal, chunk) in rows.chunks.iter().enumerate() {
            keyed_chunk(&chunk.rows, ordinal, &mut sorted);
        }
        keyed_chunk(&rows.open, rows.chunks.len(), &mut sorted);
        sort(&mut sorted);
        Self::chunked(
            rows,
            sorted.into_iter().map(|(.., position)| position).collect(),
        )
    }

    fn chunked(rows: &OccurrenceRows<T>, sorted: Vec<Position>) -> Positions<T> {
        Positions::Chunked {
            chunks: rows
                .chunks
                .iter()
                .map(|chunk| Arc::downgrade(&chunk.rows))
                .collect(),
            tail: !rows.open.is_empty(),
            sorted,
        }
    }

    pub(crate) fn for_target<'rows>(
        &'rows self,
        rows: &'rows OccurrenceRows<T>,
        wanted: &SymbolAddress,
    ) -> impl DoubleEndedIterator<Item = &'rows T> {
        self.positioned(rows, wanted).map(|(_, row)| row)
    }

    pub(crate) fn positioned<'rows>(
        &'rows self,
        rows: &'rows OccurrenceRows<T>,
        wanted: &SymbolAddress,
    ) -> impl DoubleEndedIterator<Item = (usize, &'rows T)> {
        fn selected<P>(
            sorted: &[P],
            key: impl Fn(&P) -> std::cmp::Ordering,
        ) -> std::ops::Range<usize> {
            let start = sorted.partition_point(|row| key(row).is_lt());
            let end = start + sorted[start..].partition_point(|row| key(row).is_eq());
            start..end
        }
        let positions = self.positions(rows);
        let range = match positions {
            Positions::Flat(sorted) => selected(sorted, |i| {
                rows[*i]
                    .usage_target()
                    .expect("indexed canonical usage")
                    .cmp(wanted)
            }),
            Positions::Chunked { sorted, .. } => selected(sorted, |p| {
                p.row(rows)
                    .usage_target()
                    .expect("indexed canonical usage")
                    .cmp(wanted)
            }),
        };
        range.map(move |i| match positions {
            Positions::Flat(sorted) => (sorted[i], &rows[sorted[i]]),
            Positions::Chunked { sorted, .. } => {
                let position = sorted[i];
                let start = rows
                    .chunks
                    .get(position.chunk as usize)
                    .map_or(rows.sealed_len, |chunk| chunk.start);
                (start + position.local as usize, position.row(rows))
            }
        })
    }
}

impl UsageOrder {
    /// Each used target with the number of places that use it, in target order. The rows are
    /// counted once, on the first read, and the counts are held with the order.
    pub(crate) fn counts<'rows>(
        &'rows self,
        rows: &'rows OccurrenceRows,
    ) -> impl Iterator<Item = (&'rows SymbolAddress, u64)> {
        let positions = self.positions(rows);
        self.counts
            .get_or_init(|| positions.counted(rows))
            .iter()
            .filter_map(move |(start, count)| {
                Some((positions.row(rows, *start).usage_target()?, *count))
            })
    }
}

impl Positions<StaticOccurrence> {
    fn counted(&self, rows: &OccurrenceRows) -> Vec<(usize, u64)> {
        let mut counts = Vec::new();
        let mut places = Vec::new();
        let mut start = 0;
        while start < self.len() {
            let wanted = self.row(rows, start).usage_target();
            places.clear();
            let mut next = start;
            while next < self.len() {
                let row = self.row(rows, next);
                if row.usage_target() != wanted {
                    break;
                }
                places.push(row.place());
                next += 1;
            }
            places.sort_unstable();
            places.dedup();
            counts.push((start, u64::try_from(places.len()).unwrap_or(u64::MAX)));
            start = next;
        }
        counts.shrink_to_fit();
        counts
    }
}

impl<T> Positions<T> {
    fn row<'rows>(&self, rows: &'rows OccurrenceRows<T>, position: usize) -> &'rows T {
        match self {
            Positions::Flat(sorted) => &rows[sorted[position]],
            Positions::Chunked { sorted, .. } => sorted[position].row(rows),
        }
    }

    const fn len(&self) -> usize {
        match self {
            Positions::Flat(sorted) => sorted.len(),
            Positions::Chunked { sorted, .. } => sorted.len(),
        }
    }
}

impl<T> UsageOrder<T> {
    pub(crate) fn retained_size<S: GetSizeTracker>(&self, mut tracker: S) -> (usize, S) {
        let counts = self.counts.get().map_or(0, |counts| {
            counts.capacity().saturating_mul(size_of::<(usize, u64)>())
        });
        let Some(positions) = self.positions.get() else {
            return (0, tracker);
        };
        match positions {
            Positions::Flat(sorted) => (
                sorted
                    .capacity()
                    .saturating_mul(size_of::<usize>())
                    .saturating_add(counts),
                tracker,
            ),
            Positions::Chunked { chunks, sorted, .. } => {
                let mut bytes = size_of_val(chunks.as_ref())
                    .saturating_add(sorted.capacity().saturating_mul(size_of::<Position>()))
                    .saturating_add(counts);
                for weak in chunks {
                    if weak.strong_count() == 0 && tracker.track(weak.as_ptr().cast::<()>()) {
                        bytes = bytes.saturating_add(PRIMARY_ROWS_HEADER);
                    }
                }
                (bytes, tracker)
            }
        }
    }
}

struct Layout {
    old_to_new: Vec<Option<u32>>,
    changed: Vec<bool>,
}

impl Layout {
    fn between<T>(old: &[Weak<Vec<T>>], rows: &OccurrenceRows<T>) -> Option<Self> {
        let mut current = HashMap::with_capacity(rows.chunks.len());
        for (ordinal, chunk) in rows.chunks.iter().enumerate() {
            if current
                .insert(
                    Arc::as_ptr(&chunk.rows).addr(),
                    u32::try_from(ordinal).ok()?,
                )
                .is_some()
            {
                return None;
            }
        }
        // The held Weak allocations prevent address reuse. Monotone current ordinals
        // preserve the total order among previous rows with the same canonical target.
        let mut last = None;
        let mut changed = vec![true; rows.chunks.len()];
        let mut old_to_new = Vec::with_capacity(old.len());
        for weak in old {
            let next = current.get(&weak.as_ptr().addr()).copied();
            if let Some(ordinal) = next {
                if last.is_some_and(|previous| previous >= ordinal) {
                    return None;
                }
                last = Some(ordinal);
                changed[ordinal as usize] = false;
            }
            old_to_new.push(next);
        }
        last.map(|_| Self {
            old_to_new,
            changed,
        })
    }

    fn update<T: UsageRow>(&self, rows: &OccurrenceRows<T>, old: &[Position]) -> Vec<Position> {
        let held = old
            .iter()
            .filter_map(|prior| {
                Some(Position {
                    chunk: self
                        .old_to_new
                        .get(prior.chunk as usize)
                        .copied()
                        .flatten()?,
                    local: prior.local,
                })
            })
            .collect::<Vec<_>>();
        let mut changed = Vec::new();
        for (ordinal, chunk) in rows.chunks.iter().enumerate() {
            if self.changed[ordinal] {
                keyed_chunk(&chunk.rows, ordinal, &mut changed);
            }
        }
        keyed_chunk(&rows.open, rows.chunks.len(), &mut changed);
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.incremental_usage_order",
            retained = held.len(),
            sorted = changed.len(),
            "Merged usage positions from captured occurrence chunks"
        );
        if changed.is_empty() {
            return held;
        }
        sort(&mut changed);
        let mut sorted = Vec::with_capacity(held.len() + changed.len());
        let mut remaining = held.as_slice();
        let sparse = changed
            .len()
            .saturating_mul(held.len().checked_ilog2().unwrap_or(0) as usize + 1)
            < held.len();
        for item in changed {
            let precedes = |pos: &Position| {
                keyed(pos.row(rows), *pos).expect("carried canonical usage") < item
            };
            let end = if sparse {
                remaining.partition_point(precedes)
            } else {
                remaining.iter().take_while(|pos| precedes(pos)).count()
            };
            sorted.extend_from_slice(&remaining[..end]);
            sorted.push(item.2);
            remaining = &remaining[end..];
        }
        sorted.extend_from_slice(remaining);
        sorted
    }
}

#[cfg(test)]
mod tests;
