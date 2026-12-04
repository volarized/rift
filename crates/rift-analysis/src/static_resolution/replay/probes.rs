//! Counts retained graph probes while the replay ranking admits and evicts entries.

use std::collections::HashMap;
use std::sync::Arc;

use rift_core::ContributionReference;

use super::{Entry, GraphRead};

#[derive(Default)]
pub(super) struct Probes {
    live: HashMap<ContributionReference, Users>,
}

struct Users {
    read: Arc<GraphRead>,
    count: usize,
    bytes: usize,
}

impl Probes {
    /// Acquires one claim from an entry for each of its distinct probes.
    /// A disagreement leaves the live probes unchanged.
    pub(super) fn acquire(&mut self, reads: &[Arc<GraphRead>]) -> Option<usize> {
        let mut bytes = 0_usize;
        for (position, read) in reads.iter().enumerate() {
            if let Some(users) = self.live.get_mut(&read.reference) {
                if !Arc::ptr_eq(read, &users.read) && read.expected != users.read.expected {
                    self.release(&reads[..position]);
                    return None;
                }
                users.count += 1;
            } else {
                let measured = read.allocation_bytes();
                self.live.insert(
                    read.reference.clone(),
                    Users {
                        read: Arc::clone(read),
                        count: 1,
                        bytes: measured,
                    },
                );
                bytes = bytes.saturating_add(measured);
            }
        }
        Some(bytes)
    }

    /// Releases the entry's claims and returns the charge freed by its last claims.
    pub(super) fn release(&mut self, reads: &[Arc<GraphRead>]) -> usize {
        let mut bytes = 0_usize;
        for read in reads {
            let users = self
                .live
                .get_mut(&read.reference)
                .expect("an acquired graph probe");
            users.count -= 1;
            if users.count == 0 {
                bytes = bytes.saturating_add(users.bytes);
                self.live.remove(&read.reference);
            }
        }
        bytes
    }

    /// Gives an admitted entry the Arc paid for by the live probe table.
    pub(super) fn canonicalize(&self, entry: &mut Arc<Entry>) {
        let held = |read: &GraphRead| &self.live[&read.reference].read;
        if entry
            .targets
            .iter()
            .any(|read| !Arc::ptr_eq(read, held(read)))
        {
            for read in &mut Arc::make_mut(entry).targets {
                let canonical = held(read);
                if !Arc::ptr_eq(read, canonical) {
                    *read = Arc::clone(canonical);
                }
            }
        }
    }

    pub(super) fn measurements(&self) -> (usize, usize, usize) {
        self.live.values().fold(
            (0_usize, 0_usize, 0_usize),
            |(slots, shared, full), users| {
                (
                    slots.saturating_add(users.count),
                    shared.saturating_add(users.bytes),
                    full.saturating_add(users.bytes.saturating_mul(users.count)),
                )
            },
        )
    }

    #[rift_tracing::timed("analysis.static_replay_order_probes", component = "analysis")]
    pub(super) fn into_ordered(self) -> Arc<[Arc<GraphRead>]> {
        let mut reads = self
            .live
            .into_values()
            .map(|users| users.read)
            .collect::<Vec<_>>();
        reads.sort_unstable_by(|left, right| left.reference.cmp(&right.reference));
        reads.into()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::{
        ContributionReference, DeclarationBinding, ProjectPath, ProviderId, ProviderSymbolId,
        SourceRange, SourceUnitId,
    };
    use rift_protocol::identity::SymbolFqdn;
    use rift_provider::NormalizedTarget;

    use super::{GraphRead, Probes};

    fn read(label: &str, target: bool) -> Arc<GraphRead> {
        let reference = ContributionReference::new(
            ProviderId::new("syntax").expect("test provider"),
            ProviderSymbolId::new(format!("fixture:{label}")).expect("test key"),
        );
        let expected = target.then(|| {
            let path = ProjectPath::new("entry.js").expect("path");
            let unit = SourceUnitId::for_project(&path).expect("unit");
            (
                NormalizedTarget::Symbol(
                    SymbolFqdn::parse("rift://symbol/local/~/javascript/fixture").expect("symbol"),
                ),
                DeclarationBinding::new(unit, SourceRange::new(0, 1).expect("range")),
            )
        });
        Arc::new(GraphRead {
            reference,
            expected,
        })
    }

    #[test]
    fn only_the_last_claim_releases_shared_probe_bytes() {
        let mut probes = Probes::default();
        let first = read("shared", true);
        let second = read("shared", true);
        let unique = read("other", false);
        assert!(!Arc::ptr_eq(&first, &second));
        let first_charge = probes.acquire(std::slice::from_ref(&first)).expect("first");
        let additional_charge = probes
            .acquire(&[Arc::clone(&second), Arc::clone(&unique)])
            .expect("second");
        assert_eq!(additional_charge, unique.allocation_bytes());
        assert_eq!(
            probes.measurements(),
            (
                3,
                first_charge + additional_charge,
                first_charge * 2 + additional_charge
            )
        );
        assert_eq!(probes.release(&[first]), 0);
        assert_eq!(probes.release(&[second]), first_charge);
        assert_eq!(probes.release(&[unique]), additional_charge);
        assert_eq!(probes.measurements(), (0, 0, 0));
    }

    #[test]
    fn conflicting_target_observation_rolls_back_acquired_claims() {
        let mut probes = Probes::default();
        let current = read("target", false);
        let prefix = read("prefix", true);
        let conflicting = read("target", true);
        assert!(probes.acquire(std::slice::from_ref(&current)).is_some());
        let before = probes.measurements();
        assert_eq!(probes.acquire(&[prefix, conflicting]), None);
        assert_eq!(probes.measurements(), before);
        let ordered = probes.into_ordered();
        assert_eq!(ordered.len(), 1);
        assert!(Arc::ptr_eq(&ordered[0], &current));
    }
}
