//! A sorted map that publications share.
//!
//! Its rows lie in short sorted chunks. A copy shares every chunk, and a change copies the
//! list of chunks and the chunks it reaches, so a publication pays for its own changes and
//! the publication before it keeps its rows.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::sync::Arc;

use get_size2::GetSizeTracker;
use rift_protocol::retained_arc_material;

/// A chunk with more rows is split in two.
const CHUNK_ROWS_MAX: usize = 64;

type Chunk<K, V> = Vec<(K, V)>;

#[derive(Debug)]
pub(crate) struct SortedMap<K, V> {
    /// Sorted by key across all chunks. No chunk is empty.
    chunks: Arc<Vec<Arc<Chunk<K, V>>>>,
}

impl<K, V> Clone for SortedMap<K, V> {
    fn clone(&self) -> Self {
        Self {
            chunks: Arc::clone(&self.chunks),
        }
    }
}

impl<K, V> Default for SortedMap<K, V> {
    fn default() -> Self {
        Self {
            chunks: Arc::new(Vec::new()),
        }
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for SortedMap<K, V> {
    /// Equal rows; where the chunks end says how a map was made, not what it holds.
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl<K, V> SortedMap<K, V> {
    /// Every row in key order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &(K, V)> {
        self.chunks.iter().flat_map(|chunk| chunk.iter())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// A map of `rows`, which are sorted and name each key once.
    pub(super) fn from_sorted(rows: Vec<(K, V)>) -> Self {
        let mut chunks = Vec::with_capacity(rows.len().div_ceil(CHUNK_ROWS_MAX / 2));
        let mut rows = rows.into_iter().peekable();
        while rows.peek().is_some() {
            let chunk = rows.by_ref().take(CHUNK_ROWS_MAX / 2).collect::<Vec<_>>();
            chunks.push(Arc::new(chunk));
        }
        Self {
            chunks: Arc::new(chunks),
        }
    }

    /// The first row that is not less by `order`, which compares a key with the one sought
    /// and agrees with the order of the keys.
    pub(super) fn first_from(&self, order: impl Fn(&K) -> Ordering) -> Option<&(K, V)> {
        let less = |row: &(K, V)| order(&row.0) == Ordering::Less;
        let chunk = self
            .chunks
            .partition_point(|chunk| chunk.last().is_some_and(less));
        let chunk = self.chunks.get(chunk)?;
        chunk.get(chunk.partition_point(less))
    }

    /// The row whose key is equal by `order`.
    pub(super) fn find(&self, order: impl Fn(&K) -> Ordering) -> Option<&(K, V)> {
        self.first_from(&order)
            .filter(|row| order(&row.0) == Ordering::Equal)
    }

    pub(crate) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
        mut measure: impl FnMut(&K, &V, T) -> (usize, T),
    ) -> (usize, T) {
        retained_arc_material(&self.chunks, tracker, |chunks, tracker| {
            let list = chunks
                .capacity()
                .saturating_mul(size_of::<Arc<Chunk<K, V>>>());
            chunks
                .iter()
                .fold((list, tracker), |(bytes, tracker), chunk| {
                    let (held, tracker) = retained_arc_material(chunk, tracker, |rows, tracker| {
                        let own = rows.capacity().saturating_mul(size_of::<(K, V)>());
                        rows.iter()
                            .fold((own, tracker), |(bytes, tracker), (key, row)| {
                                let (row, tracker) = measure(key, row, tracker);
                                (bytes.saturating_add(row), tracker)
                            })
                    });
                    (bytes.saturating_add(held), tracker)
                })
        })
    }
}

impl<K: Ord, V> SortedMap<K, V> {
    /// The chunk that holds `key`, or would.
    fn chunk_of<Q: Ord + ?Sized>(&self, key: &Q) -> usize
    where
        K: Borrow<Q>,
    {
        self.chunks
            .partition_point(|chunk| {
                chunk
                    .first()
                    .is_some_and(|(first, _)| first.borrow() <= key)
            })
            .saturating_sub(1)
    }

    /// Starts at the first key at or after the lower bound.
    pub(super) fn starting_at<'a>(&'a self, key: &'a K) -> impl Iterator<Item = &'a (K, V)> {
        self.chunks[self.chunk_of(key)..]
            .iter()
            .flat_map(|chunk| chunk.iter())
            .skip_while(move |(held, _)| held < key)
    }

    pub(crate) fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let chunk = self.chunks.get(self.chunk_of(key))?;
        let row = chunk
            .binary_search_by(|(held, _)| held.borrow().cmp(key))
            .ok()?;
        chunk.get(row).map(|(_, row)| row)
    }
}

impl<K: Ord + Clone, V: Clone> SortedMap<K, V> {
    /// Sets the row at `key` and returns the one it replaces.
    pub(crate) fn insert(&mut self, key: K, row: V) -> Option<V> {
        let at = self.chunk_of(&key);
        let chunks = Arc::make_mut(&mut self.chunks);
        let Some(chunk) = chunks.get_mut(at).map(Arc::make_mut) else {
            chunks.push(Arc::new(vec![(key, row)]));
            return None;
        };
        match chunk.binary_search_by(|(held, _)| held.cmp(&key)) {
            Ok(found) => Some(std::mem::replace(&mut chunk[found].1, row)),
            Err(place) => {
                chunk.insert(place, (key, row));
                if chunk.len() > CHUNK_ROWS_MAX {
                    let rest = chunk.split_off(CHUNK_ROWS_MAX / 2);
                    chunks.insert(at + 1, Arc::new(rest));
                }
                None
            }
        }
    }

    /// Takes the row at `key` out.
    pub(crate) fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let at = self.chunk_of(key);
        let found = self
            .chunks
            .get(at)?
            .binary_search_by(|(held, _)| held.borrow().cmp(key))
            .ok()?;
        let chunks = Arc::make_mut(&mut self.chunks);
        let chunk = Arc::make_mut(chunks.get_mut(at)?);
        let (_, row) = chunk.remove(found);
        if chunk.is_empty() {
            chunks.remove(at);
        }
        Some(row)
    }
}

impl<K: Eq, V: Eq> Eq for SortedMap<K, V> {}

impl<K: serde::Serialize, V: serde::Serialize> serde::Serialize for SortedMap<K, V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter().map(|(key, value)| (key, value)))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn edits_equal_those_of_a_sorted_map_and_leave_copies_alone() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut draw = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        let mut map = SortedMap::default();
        let mut expected = BTreeMap::new();
        let mut copies = Vec::new();
        for step in 0..6_000_u64 {
            let key = draw(700);
            // The second half removes more than it adds, so chunks become empty.
            let added = if step < 3_000 { 7 } else { 2 };
            if draw(10) < added {
                assert_eq!(map.insert(key, step), expected.insert(key, step));
            } else {
                assert_eq!(map.remove(&key), expected.remove(&key));
            }
            let asked = draw(700);
            assert_eq!(map.get(&asked), expected.get(&asked));
            assert_eq!(
                map.find(|key| key.cmp(&asked)).map(|(_, row)| row),
                expected.get(&asked)
            );
            assert_eq!(
                map.first_from(|key| key.cmp(&asked))
                    .map(|(key, row)| (key, row)),
                expected.range(asked..).next()
            );
            if step % 500 == 0 {
                copies.push((map.clone(), expected.clone()));
            }
        }
        copies.push((map, expected));
        for (map, expected) in copies {
            assert!(map.iter().map(|(key, row)| (key, row)).eq(expected.iter()));
            assert!(map.chunks.iter().all(|chunk| !chunk.is_empty()));
            assert_eq!(SortedMap::from_sorted(expected.into_iter().collect()), map);
        }
    }

    #[test]
    fn an_edit_copies_one_chunk() {
        let mut map = SortedMap::default();
        for key in 0..1_000_u32 {
            map.insert(key, key);
        }
        let before = map.clone();
        map.insert(500, 0);
        let copied = map
            .chunks
            .iter()
            .zip(before.chunks.iter())
            .filter(|(after, before)| !Arc::ptr_eq(after, before))
            .count();
        assert_eq!(copied, 1);
        assert_eq!(before.get(&500), Some(&500));
    }
}
