use std::sync::Arc;

use rift_protocol::index::StoredEdge;

use super::{Entries, Held, Key, Record};

impl Entries {
    pub(super) fn insert(
        &mut self,
        record: &Arc<Record>,
        claims: &[StoredEdge],
        publication: u64,
        count_max: usize,
        bytes_max: usize,
    ) {
        let key = record.key();
        let old = self.records.get(&key);
        // A question that began before an edit can end after one that began behind it. The
        // claims of the later publication stay.
        if old.is_some_and(|held| held.publication > publication) {
            return;
        }
        let mut rows = old
            .filter(|held| held.publication == publication && held.record.files.same(&record.files))
            .map_or_else(Vec::new, |held| held.claims.clone());
        rows.extend_from_slice(claims);
        rows.sort_by(StoredEdge::stored_order);
        rows.dedup();
        // Charge key copies in all three directories, their tree nodes, and shared metadata in full.
        let key_bytes = rift_protocol::retained_bytes([&key.0])
            .saturating_add(rift_protocol::retained_bytes([&key.1]))
            .saturating_add(rift_protocol::retained_bytes([&key.2]))
            .saturating_add(key.5.capacity())
            .saturating_add(std::mem::size_of::<Key>());
        let bytes = record
            .bytes()
            .saturating_add(rift_protocol::retained_bytes(&rows))
            .saturating_add(
                rows.capacity()
                    .saturating_mul(std::mem::size_of::<StoredEdge>()),
            )
            .saturating_add(key_bytes.saturating_mul(6))
            .saturating_add(rift_protocol::btree_material_bytes::<Key, Held>(8));
        let count = rows.len().saturating_add(1);
        if count > count_max || bytes > bytes_max {
            self.log_bound(count_max, bytes_max);
            return;
        }
        self.remove(&key);
        while self.count.saturating_add(count) > count_max
            || self.bytes.saturating_add(bytes) > bytes_max
        {
            let Some(key) = self.oldest.first_key_value().map(|(_, key)| key.clone()) else {
                break;
            };
            self.remove(&key);
            self.log_bound(count_max, bytes_max);
        }
        self.order = self.order.saturating_add(1);
        self.count = self.count.saturating_add(count);
        self.bytes = self.bytes.saturating_add(bytes);
        self.oldest.insert(self.order, key.clone());
        self.by_address
            .entry(record.address.clone())
            .or_default()
            .insert(key.clone());
        self.by_source
            .entry(record.source.without_range())
            .or_default()
            .insert(key.clone());
        self.records.insert(
            key,
            Arc::new(Held {
                record: Arc::clone(record),
                claims: rows,
                publication,
                order: self.order,
                bytes,
            }),
        );
    }

    pub(super) fn release_oldest(&mut self) -> bool {
        let Some(key) = self.oldest.first_key_value().map(|(_, key)| key.clone()) else {
            return false;
        };
        self.remove(&key);
        true
    }

    pub(super) fn remove(&mut self, key: &Key) {
        if let Some(held) = self.records.remove(key) {
            self.count = self
                .count
                .saturating_sub(held.claims.len().saturating_add(1));
            self.bytes = self.bytes.saturating_sub(held.bytes);
            self.oldest.remove(&held.order);
            if let Some(keys) = self.by_address.get_mut(&key.0) {
                keys.remove(key);
                if keys.is_empty() {
                    self.by_address.remove(&key.0);
                }
            }
            if let Some(keys) = self.by_source.get_mut(&key.2) {
                keys.remove(key);
                if keys.is_empty() {
                    self.by_source.remove(&key.2);
                }
            }
        }
    }

    fn log_bound(&mut self, records_max: usize, bytes_max: usize) {
        if !self.logged_bound {
            self.logged_bound = true;
            rift_tracing::debug!(
                component = "edges",
                records_max,
                bytes_max,
                "retained target records reached their bound; the oldest whole targets are released"
            );
        }
    }
}
