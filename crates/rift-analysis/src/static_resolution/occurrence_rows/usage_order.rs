//! Canonical usage positions ordered by target and occurrence order.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use get_size2::GetSizeTracker;
use rift_protocol::identity::SymbolAddress;
use rift_provider::NormalizedTarget;

use super::{OccurrenceRows, PRIMARY_ROWS_HEADER, StaticOccurrence};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    chunk: u32,
    local: u32,
}

impl Position {
    fn row(self, rows: &OccurrenceRows) -> &StaticOccurrence {
        let chunk = self.chunk as usize;
        if chunk == rows.chunks.len() {
            &rows.open[self.local as usize]
        } else {
            &rows.chunks[chunk].rows[self.local as usize]
        }
    }
}

fn target(row: &StaticOccurrence) -> Option<&SymbolAddress> {
    match &row.target {
        NormalizedTarget::Symbol(symbol) if row.is_usage() => Some(symbol),
        _ => None,
    }
}

#[derive(Default, Debug)]
pub(crate) struct UsageOrder {
    positions: Positions,
}

#[derive(Debug)]
enum Positions {
    Flat(Vec<usize>),
    Chunked {
        chunks: Box<[Weak<Vec<StaticOccurrence>>]>,
        tail: bool,
        sorted: Vec<Position>,
    },
}

impl Default for Positions {
    fn default() -> Self {
        Self::Flat(Vec::new())
    }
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

fn keyed_chunk<'rows>(
    rows: &'rows [StaticOccurrence],
    chunk: usize,
    selected: &mut Vec<(&'rows SymbolAddress, Position)>,
) {
    let chunk = u32::try_from(chunk).expect("checked chunk count");
    selected.extend(rows.iter().enumerate().filter_map(|(local, row)| {
        let local = u32::try_from(local).expect("checked chunk length");
        Some((target(row)?, Position { chunk, local }))
    }));
}

impl UsageOrder {
    pub(crate) fn build(rows: &OccurrenceRows, previous: Option<&Arc<Self>>) -> Arc<Self> {
        if usize::BITS < 64
            || rows.chunks.is_empty()
            || u32::try_from(rows.chunks.len()).is_err()
            || u32::try_from(rows.open.len()).is_err()
            || rows
                .chunks
                .iter()
                .any(|chunk| u32::try_from(chunk.rows.len()).is_err())
        {
            let mut keyed = rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| Some((target(row)?, i)))
                .collect::<Vec<_>>();
            sort(&mut keyed);
            return Arc::new(Self {
                positions: Positions::Flat(
                    keyed.into_iter().map(|(_, position)| position).collect(),
                ),
            });
        }
        if let Some(previous) = previous
            && let Positions::Chunked {
                chunks,
                tail,
                sorted,
            } = &previous.positions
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
                return Self::chunked(rows, layout.update(rows, sorted));
            }
        }
        let mut keyed = Vec::new();
        for (ordinal, chunk) in rows.chunks.iter().enumerate() {
            keyed_chunk(&chunk.rows, ordinal, &mut keyed);
        }
        keyed_chunk(&rows.open, rows.chunks.len(), &mut keyed);
        sort(&mut keyed);
        Self::chunked(
            rows,
            keyed.into_iter().map(|(_, position)| position).collect(),
        )
    }

    fn chunked(rows: &OccurrenceRows, sorted: Vec<Position>) -> Arc<Self> {
        Arc::new(Self {
            positions: Positions::Chunked {
                chunks: rows
                    .chunks
                    .iter()
                    .map(|chunk| Arc::downgrade(&chunk.rows))
                    .collect(),
                tail: !rows.open.is_empty(),
                sorted,
            },
        })
    }

    pub(crate) fn for_target<'rows>(
        &'rows self,
        rows: &'rows OccurrenceRows,
        wanted: &SymbolAddress,
    ) -> impl Iterator<Item = &'rows StaticOccurrence> {
        fn selected<T>(
            sorted: &[T],
            key: impl Fn(&T) -> std::cmp::Ordering,
        ) -> std::ops::Range<usize> {
            let start = sorted.partition_point(|row| key(row).is_lt());
            let end = start + sorted[start..].partition_point(|row| key(row).is_eq());
            start..end
        }
        let range = match &self.positions {
            Positions::Flat(sorted) => selected(sorted, |i| {
                target(&rows[*i])
                    .expect("indexed canonical usage")
                    .cmp(wanted)
            }),
            Positions::Chunked { sorted, .. } => selected(sorted, |p| {
                target(p.row(rows))
                    .expect("indexed canonical usage")
                    .cmp(wanted)
            }),
        };
        range.map(|i| match &self.positions {
            Positions::Flat(sorted) => &rows[sorted[i]],
            Positions::Chunked { sorted, .. } => sorted[i].row(rows),
        })
    }

    pub(crate) fn retained_size<T: GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        match &self.positions {
            Positions::Flat(sorted) => (
                sorted.capacity().saturating_mul(size_of::<usize>()),
                tracker,
            ),
            Positions::Chunked { chunks, sorted, .. } => {
                let mut bytes = size_of_val(chunks.as_ref())
                    .saturating_add(sorted.capacity().saturating_mul(size_of::<Position>()));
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
    fn between(old: &[Weak<Vec<StaticOccurrence>>], rows: &OccurrenceRows) -> Option<Self> {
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

    fn update(&self, rows: &OccurrenceRows, old: &[Position]) -> Vec<Position> {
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
                (
                    target(pos.row(rows)).expect("carried canonical usage"),
                    *pos,
                ) < item
            };
            let end = if sparse {
                remaining.partition_point(precedes)
            } else {
                remaining.iter().take_while(|pos| precedes(pos)).count()
            };
            sorted.extend_from_slice(&remaining[..end]);
            sorted.push(item.1);
            remaining = &remaining[end..];
        }
        sorted.extend_from_slice(remaining);
        sorted
    }
}

#[cfg(test)]
mod tests;
