//! Values kept within a bound in bytes, the least recently used released first.

use std::collections::BTreeMap;

/// Values by key. One that would pass the bound releases those nobody asked for the longest.
#[derive(Debug)]
pub(super) struct Kept<Key, Value> {
    bytes_max: usize,
    bytes: usize,
    uses: u64,
    values: BTreeMap<Key, Held<Value>>,
}

#[derive(Debug)]
struct Held<Value> {
    value: Value,
    bytes: usize,
    used: u64,
}

impl<Key: Clone + Ord, Value> Kept<Key, Value> {
    pub(super) const fn within(bytes_max: usize) -> Self {
        Self {
            bytes_max,
            bytes: 0,
            uses: 0,
            values: BTreeMap::new(),
        }
    }

    /// The value of `key`, which is now the most recently used.
    pub(super) fn get(&mut self, key: &Key) -> Option<&Value> {
        self.uses = self.uses.saturating_add(1);
        let held = self.values.get_mut(key)?;
        held.used = self.uses;
        Some(&held.value)
    }

    /// Keeps `value`, which holds `bytes`, in place of the earlier one of `key`. A value over
    /// the whole bound is not kept and releases no other. Answers whether `value` is kept.
    pub(super) fn insert(&mut self, key: Key, value: Value, bytes: usize) -> bool {
        self.remove(&key);
        if bytes > self.bytes_max {
            return false;
        }
        while self.bytes.saturating_add(bytes) > self.bytes_max {
            let oldest = self.values.iter().min_by_key(|(_, held)| held.used);
            let Some(oldest) = oldest.map(|(key, _)| key.clone()) else {
                break;
            };
            self.remove(&oldest);
        }
        self.uses = self.uses.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
        let used = self.uses;
        self.values.insert(key, Held { value, bytes, used });
        true
    }

    /// Releases each value `keep` refuses.
    pub(super) fn retain(&mut self, keep: impl Fn(&Value) -> bool) {
        self.values.retain(|_, held| keep(&held.value));
        self.bytes = self.values.values().map(|held| held.bytes).sum();
    }

    fn remove(&mut self, key: &Key) {
        if let Some(held) = self.values.remove(key) {
            self.bytes = self.bytes.saturating_sub(held.bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Kept;

    #[test]
    fn the_value_nobody_asked_for_the_longest_is_released_first() {
        let mut kept = Kept::within(10);
        assert!(kept.insert("first", 1, 4));
        assert!(kept.insert("second", 2, 4));
        assert_eq!(kept.get(&"first"), Some(&1));
        assert!(kept.insert("third", 3, 4));
        assert_eq!(kept.get(&"second"), None);
        assert_eq!(kept.get(&"first"), Some(&1));
        assert_eq!(kept.get(&"third"), Some(&3));
    }

    #[test]
    fn a_value_over_the_whole_bound_releases_no_other() {
        let mut kept = Kept::within(10);
        assert!(kept.insert("small", 1, 10));
        assert!(!kept.insert("large", 2, 11));
        assert_eq!(kept.get(&"large"), None);
        assert_eq!(kept.get(&"small"), Some(&1));
    }

    #[test]
    fn a_replaced_or_refused_value_gives_its_bytes_back() {
        let mut kept = Kept::within(10);
        assert!(kept.insert("one", 1, 8));
        assert!(kept.insert("one", 2, 3));
        assert!(kept.insert("two", 3, 7));
        assert_eq!(kept.get(&"one"), Some(&2));
        kept.retain(|value| *value != 3);
        assert_eq!(kept.get(&"two"), None);
        assert!(kept.insert("three", 4, 7));
        assert_eq!(kept.get(&"one"), Some(&2));
    }
}
