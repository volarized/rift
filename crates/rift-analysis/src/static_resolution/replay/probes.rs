//! Counts retained graph probes while the replay ranking admits and evicts entries.

use std::borrow::Borrow;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use rift_core::ContributionReference;

use super::shared_map::SharedMap;
use super::{Entry, GraphRead};

/// A probe found by its reference alone.
#[derive(Clone, Debug)]
struct ByReference(Arc<GraphRead>);

impl Borrow<ContributionReference> for ByReference {
    fn borrow(&self) -> &ContributionReference {
        &self.0.reference
    }
}

impl Hash for ByReference {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.reference.hash(state);
    }
}

impl PartialEq for ByReference {
    fn eq(&self, other: &Self) -> bool {
        self.0.reference == other.0.reference
    }
}

impl Eq for ByReference {}

/// The live probes. One publication hands them to the next, so only the claims of the
/// entries that come and go are counted.
#[derive(Clone, Debug, Default)]
pub(super) struct Probes {
    live: SharedMap<ByReference, Users>,
    claims: usize,
    bytes: usize,
    unshared_bytes: usize,
}

#[derive(Clone, Copy, Debug)]
struct Users {
    count: usize,
    bytes: usize,
}

impl Probes {
    /// Acquires one claim from an entry for each of its distinct probes.
    /// A disagreement leaves the live probes unchanged.
    pub(super) fn acquire(&mut self, reads: &[Arc<GraphRead>]) -> Option<()> {
        for (position, read) in reads.iter().enumerate() {
            let held = self.live.get_key_value(&read.reference).map(|(held, _)| {
                Arc::ptr_eq(read, &held.0)
                    || read.expected == held.0.expected && read.follows == held.0.follows
            });
            let bytes = match held {
                Some(false) => {
                    self.release(&reads[..position]);
                    return None;
                }
                Some(true) => {
                    let users = self.live.get_mut(&read.reference).expect("a live probe");
                    users.count += 1;
                    users.bytes
                }
                None => {
                    let bytes = read.allocation_bytes();
                    self.live
                        .insert(ByReference(Arc::clone(read)), Users { count: 1, bytes });
                    self.bytes = self.bytes.saturating_add(bytes);
                    bytes
                }
            };
            self.claims += 1;
            self.unshared_bytes = self.unshared_bytes.saturating_add(bytes);
        }
        Some(())
    }

    /// Releases the entry's claims.
    pub(super) fn release(&mut self, reads: &[Arc<GraphRead>]) {
        for read in reads {
            let users = self
                .live
                .get_mut(&read.reference)
                .expect("an acquired graph probe");
            users.count -= 1;
            let Users { count, bytes } = *users;
            self.claims -= 1;
            self.unshared_bytes = self.unshared_bytes.saturating_sub(bytes);
            if count == 0 {
                self.bytes = self.bytes.saturating_sub(bytes);
                self.live.remove(&read.reference);
            }
        }
    }

    /// Puts `read` in place of the live probe of the same declaration, for all its claims.
    pub(super) fn replace(&mut self, read: &Arc<GraphRead>) {
        if let Some(users) = self.live.get(&read.reference).copied() {
            self.live.remove(&read.reference);
            self.live.insert(ByReference(Arc::clone(read)), users);
        }
    }

    /// Gives an admitted entry the Arc paid for by the live probe table.
    pub(super) fn canonicalize(&self, entry: &mut Arc<Entry>) {
        let held = |read: &GraphRead| {
            let (held, _) = self
                .live
                .get_key_value(&read.reference)
                .expect("an acquired graph probe");
            &held.0
        };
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

    pub(super) const fn len(&self) -> usize {
        self.live.len()
    }

    /// The charge of the live probes, each counted once.
    pub(super) const fn bytes(&self) -> usize {
        self.bytes
    }

    /// The claims, and the charge of the live probes counted once for each claim.
    pub(super) const fn claims(&self) -> (usize, usize) {
        (self.claims, self.unshared_bytes)
    }

    #[cfg(test)]
    pub(super) fn shares_every_part(&self, other: &Self) -> bool {
        self.live.shares_every_part(&other.live)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::{
        ContributionReference, DeclarationBinding, ProjectPath, ProviderId, ProviderSymbolId,
        SourceRange, SourceUnitId,
    };
    use rift_protocol::identity::SymbolAddress;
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
                    SymbolAddress::parse("rift://symbol/javascript/fixture").expect("symbol"),
                ),
                DeclarationBinding::new(unit, SourceRange::new(0, 1).expect("range")),
            )
        });
        Arc::new(GraphRead {
            reference,
            expected,
            follows: false,
        })
    }

    #[test]
    fn only_the_last_claim_releases_shared_probe_bytes() {
        let mut probes = Probes::default();
        let first = read("shared", true);
        let second = read("shared", true);
        let unique = read("other", false);
        assert!(!Arc::ptr_eq(&first, &second));
        let (shared_bytes, unique_bytes) = (first.allocation_bytes(), unique.allocation_bytes());
        probes.acquire(std::slice::from_ref(&first)).expect("first");
        probes
            .acquire(&[Arc::clone(&second), Arc::clone(&unique)])
            .expect("second");
        assert_eq!(probes.bytes(), shared_bytes + unique_bytes);
        assert_eq!(probes.claims(), (3, shared_bytes * 2 + unique_bytes));
        let next = probes.clone();
        probes.release(&[first]);
        assert_eq!(probes.bytes(), shared_bytes + unique_bytes);
        probes.release(&[second]);
        assert_eq!(probes.bytes(), unique_bytes);
        probes.release(&[unique]);
        assert_eq!(
            (probes.len(), probes.bytes(), probes.claims()),
            (0, 0, (0, 0))
        );
        assert_eq!((next.len(), next.bytes()), (2, shared_bytes + unique_bytes));
    }

    #[test]
    fn conflicting_target_observation_rolls_back_acquired_claims() {
        let mut probes = Probes::default();
        let current = read("target", false);
        let prefix = read("prefix", true);
        let conflicting = read("target", true);
        assert!(probes.acquire(std::slice::from_ref(&current)).is_some());
        let before = (probes.len(), probes.bytes(), probes.claims());
        assert_eq!(probes.acquire(&[prefix, conflicting]), None);
        assert_eq!((probes.len(), probes.bytes(), probes.claims()), before);
        assert_eq!(probes.acquire(&[current]), Some(()));
    }
}
