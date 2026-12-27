//! A keyed map that one publication hands to the next at the cost of the entries that change.

use std::borrow::Borrow;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash};
use std::sync::Arc;

/// The entries of the largest maps, about a million, leave some hundred in each part.
const PARTS: usize = 4096;

/// The entries of one part, by the number their key had when it came in. The number is kept
/// beside the key, so a copy or a growing part never hashes a key again.
pub(super) type Part<K, V> = Vec<(u64, K, V)>;

/// Entries in parts that clones share. A write copies the part it falls into while another
/// map holds that part, and only once: a series of writes costs at most one copy of every
/// part it touches, and a clone costs one pointer for each part. Only the key a call names
/// is hashed.
pub(in crate::static_resolution) struct SharedMap<K, V> {
    hasher: RandomState,
    parts: Box<[Arc<Part<K, V>>]>,
    len: usize,
}

impl<K, V> Default for SharedMap<K, V> {
    fn default() -> Self {
        let empty = Arc::new(Part::new());
        Self {
            hasher: RandomState::new(),
            parts: (0..PARTS).map(|_| Arc::clone(&empty)).collect(),
            len: 0,
        }
    }
}

impl<K, V> Clone for SharedMap<K, V> {
    fn clone(&self) -> Self {
        Self {
            hasher: self.hasher.clone(),
            parts: self.parts.clone(),
            len: self.len,
        }
    }
}

impl<K, V> std::fmt::Debug for SharedMap<K, V> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SharedMap")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl<K, V> SharedMap<K, V> {
    pub(super) const fn len(&self) -> usize {
        self.len
    }

    /// Every entry with its number, in no order. Several workers can walk the parts.
    pub(super) fn parts(&self) -> &[Arc<Part<K, V>>] {
        &self.parts
    }

    /// Whether both hold the very same entries.
    #[cfg(test)]
    pub(super) fn shares_every_part(&self, other: &Self) -> bool {
        self.parts
            .iter()
            .zip(&other.parts)
            .all(|(first, second)| Arc::ptr_eq(first, second))
    }
}

/// The first position in `part` that can hold a key with this number, and the position of
/// `key` when the part holds it.
fn find<K, V, Q>(part: &Part<K, V>, hash: u64, key: &Q) -> (usize, Option<usize>)
where
    K: Borrow<Q>,
    Q: Eq + ?Sized,
{
    let start = part.partition_point(|(held, _, _)| *held < hash);
    let found = part[start..]
        .iter()
        .take_while(|(held, _, _)| *held == hash)
        .position(|(_, held, _)| held.borrow() == key);
    (start, found.map(|found| start + found))
}

/// The position of `key`, whose number is `hash`, in a part of a map it can fall into.
pub(super) fn position<K, V, Q>(part: &Part<K, V>, hash: u64, key: &Q) -> Option<usize>
where
    K: Borrow<Q>,
    Q: Eq + ?Sized,
{
    find(part, hash, key).1
}

impl<K: Eq + Hash + Clone, V: Clone> SharedMap<K, V> {
    /// Which part `key` falls into.
    pub(super) fn part_of<Q>(&self, key: &Q) -> usize
    where
        K: Borrow<Q>,
        Q: Hash + ?Sized,
    {
        self.place(key).1
    }

    /// The number of `key` and the part it falls into.
    fn place<Q: Hash + ?Sized>(&self, key: &Q) -> (u64, usize) {
        let hash = self.hasher.hash_one(key);
        let part = usize::try_from(hash % PARTS as u64).unwrap_or_default();
        (hash, part)
    }

    pub(super) fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.get_key_value(key).map(|(_, value)| value)
    }

    /// The key as this map holds it, with its value.
    pub(super) fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let (hash, part) = self.place(key);
        let part = &self.parts[part];
        let (_, held, value) = &part[find(part, hash, key).1?];
        Some((held, value))
    }

    pub(super) fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let (hash, part) = self.place(key);
        // A miss leaves a shared part shared.
        let found = find(&self.parts[part], hash, key).1?;
        Some(&mut Arc::make_mut(&mut self.parts[part])[found].2)
    }

    pub(super) fn insert(&mut self, key: K, value: V) -> Option<V> {
        let (hash, part) = self.place(&key);
        let (start, found) = find(&self.parts[part], hash, &key);
        let part = Arc::make_mut(&mut self.parts[part]);
        if let Some(found) = found {
            return Some(std::mem::replace(&mut part[found].2, value));
        }
        part.insert(start, (hash, key, value));
        self.len += 1;
        None
    }

    pub(super) fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let (hash, part) = self.place(key);
        let found = find(&self.parts[part], hash, key).1?;
        self.len -= 1;
        Some(Arc::make_mut(&mut self.parts[part]).remove(found).2)
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, SharedMap};

    #[test]
    fn a_write_copies_only_the_part_it_falls_into() {
        let mut first = SharedMap::default();
        for number in 0..10_000_u32 {
            assert_eq!(first.insert(number, number), None);
        }
        let mut second = first.clone();
        assert_eq!(second.insert(7, 70), Some(7));
        assert_eq!(second.remove(&20_000), None);
        assert_eq!(second.remove(&8), Some(8));
        *second.get_mut(&9).expect("held") = 90;
        let copied = first
            .parts()
            .iter()
            .zip(second.parts())
            .filter(|(first, second)| !Arc::ptr_eq(first, second))
            .count();
        assert!((1..=3).contains(&copied), "{copied} parts copied");
        assert_eq!((first.len(), second.len()), (10_000, 9_999));
        assert_eq!(
            [7, 8, 9].map(|key| first.get(&key).copied()),
            [7, 8, 9].map(Some)
        );
        assert_eq!(
            [7, 8, 9].map(|key| second.get(&key).copied()),
            [Some(70), None, Some(90)]
        );
    }
}
