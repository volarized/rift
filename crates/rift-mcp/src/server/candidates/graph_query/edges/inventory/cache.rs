//! Inventory answers retained by their source and configuration publication.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rift_protocol::read::{ReadWarning, SymbolAddress};
use rift_server::EngineInventorySelection;
use tokio::time::Instant;

use super::InventoryRead;
use super::begun::BegunReads;
use super::installation::Installation;
use crate::server::candidates::graph_query::installed::InstalledRefusals;

/// Most inventory records the cache retains across selections, each answer charged one more.
/// An answer past it is not retained and is read from the engine again on the next request.
const RETAINED_RECORDS_MAX: usize = 200_000;

/// What an inventory read asked about.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) enum InventoryAsked {
    /// Each declaration of the project.
    #[default]
    Project,
    /// Just the declarations whose names can supply the calls.
    Named(Vec<SymbolAddress>),
    /// Each declaration in a language that infers types, for the edges that end in the project.
    Inferring,
    /// What can have an edge to this type of the project.
    Incoming(SymbolAddress),
}

/// The facts a read selects, the declarations it reads them from, and the packages that were
/// installed when it began.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct InventoryKey {
    pub(super) selection: EngineInventorySelection,
    pub(super) asked: InventoryAsked,
    /// Where the packages cannot be compared, the read is kept for its own question alone.
    pub(super) installation: Installation,
}

#[cfg(test)]
impl From<EngineInventorySelection> for InventoryKey {
    fn from(selection: EngineInventorySelection) -> Self {
        Self {
            selection,
            asked: InventoryAsked::Project,
            installation: Installation::without_packages(),
        }
    }
}

/// Engine answers owned by one published source and configuration.
#[derive(Debug, Default)]
pub(crate) struct EngineInventoryCache {
    pub(in crate::server) targets: super::super::retained::RetainedTargets,
    /// Reads of many declarations. A read holds the lock while it asks, so that a second
    /// question waits for its answer.
    pub(super) entries: tokio::sync::Mutex<InventoryEntries>,
    /// The edges to single types. No read holds the lock while it asks.
    pub(super) incoming: tokio::sync::Mutex<InventoryEntries>,
    /// What the reads learned that no question has read to their end.
    pub(super) begun: BegunReads,
    /// Packages whose refused installed sources this publication has logged.
    pub(in crate::server) refusals: Arc<InstalledRefusals>,
    /// Whether this publication has logged that its installed packages are too many to compare.
    pub(super) has_logged_bound: Arc<AtomicBool>,
}

impl EngineInventoryCache {
    pub(crate) fn bound_targets(&self, memory: u64) {
        self.targets.bound(memory);
    }

    pub(crate) fn release_target(&self) -> bool {
        self.targets.release_oldest()
    }

    /// A cache without answers for another snapshot over the same installed packages, whose
    /// refusals stay logged.
    pub(crate) fn for_snapshot(&self) -> Self {
        Self {
            targets: super::super::retained::RetainedTargets::default(),
            entries: tokio::sync::Mutex::default(),
            incoming: tokio::sync::Mutex::default(),
            begun: BegunReads::default(),
            refusals: Arc::clone(&self.refusals),
            has_logged_bound: Arc::clone(&self.has_logged_bound),
        }
    }

    /// Share declaration records after a project edit; claims belong to the old publication.
    pub(crate) fn after_edit(&self) -> Self {
        Self {
            targets: self.targets.next_publication(),
            ..Self::default()
        }
    }

    /// Whether a read that began at `start` or later left answers that the same question goes
    /// on from.
    pub(in crate::server::candidates::graph_query) fn goes_on_since(&self, start: Instant) -> bool {
        self.begun.has_grown_since(start)
    }
}

#[cfg(test)]
impl EngineInventoryCache {
    /// Forgets every answer, so the next read asks the engine again.
    pub(crate) async fn clear(&self) {
        self.entries.lock().await.reads.clear();
        self.incoming.lock().await.reads.clear();
        self.begun.clear();
    }
}

#[derive(Debug, Default)]
pub(super) struct InventoryEntries {
    reads: Vec<SavedInventory>,
}

#[derive(Debug)]
struct SavedInventory {
    key: InventoryKey,
    read: Arc<InventoryRead>,
    expires: Option<Instant>,
}

impl InventoryEntries {
    /// Whether a read of `selection` about the whole project is kept, for whichever packages.
    pub(super) fn holds(&self, selection: EngineInventorySelection) -> bool {
        self.reads.iter().any(|held| {
            held.key.selection == selection && held.key.asked == InventoryAsked::Project
        })
    }

    pub(super) fn get(
        &mut self,
        key: impl Into<InventoryKey>,
        now: Instant,
    ) -> Option<Arc<InventoryRead>> {
        let key = key.into();
        self.reads
            .retain(|held| held.expires.is_none_or(|end| now < end));
        self.reads
            .iter()
            .find(|held| held.key == key)
            .map(|held| Arc::clone(&held.read))
    }

    /// Keeps `read` for the next question about `key`, and tells whether it stays as long as
    /// the publication does.
    pub(super) fn remember(
        &mut self,
        key: impl Into<InventoryKey>,
        read: Arc<InventoryRead>,
        end: Instant,
    ) -> bool {
        let key = key.into();
        // Installed bytes and engine positions belong to this request's capture.
        // Reread external targets on the next request rather than retain unverified files.
        if read.leaves_project
            || !read.installed.is_empty()
            || !read.named_package_symbols.is_empty()
        {
            return false;
        }
        // Let the next read observe engine progress before this request's deadline.
        if read.warnings.iter().any(|warning| {
            matches!(
                warning,
                ReadWarning::EngineAnalysisUnavailable { .. }
                    | ReadWarning::CapabilityUnavailable { .. }
            )
        }) {
            return false;
        }
        let charged = read.records.saturating_add(1);
        if charged > RETAINED_RECORDS_MAX {
            return false;
        }
        // What was read for other installed packages answers no question any more, but for the
        // question it belongs to.
        self.reads.retain(|held| {
            let is_current = held.key.installation == key.installation;
            held.key != key && (is_current || held.expires.is_some())
        });
        while !self.reads.is_empty()
            && self
                .reads
                .iter()
                .map(|held| held.read.records.saturating_add(1))
                .sum::<usize>()
                .saturating_add(charged)
                > RETAINED_RECORDS_MAX
        {
            self.reads.remove(0);
        }
        let provisional = read.partial
            || !key.installation.is_comparable()
            || read
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::EngineReadinessUnconfirmed { .. }));
        self.reads.push(SavedInventory {
            key,
            read,
            expires: provisional.then_some(end),
        });
        !provisional
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection() -> EngineInventorySelection {
        EngineInventorySelection {
            calls: true,
            references: false,
            reference_sites: rift_server::ReferenceSites::Uses,
            types: rift_search::sparql::TypeSelection::default(),
            enclosing: false,
            occurrences: None,
            batch_inputs: 4,
        }
    }

    #[test]
    fn unconfirmed_inventory_is_reused_until_its_request_deadline() {
        let now = Instant::now();
        let end = now + std::time::Duration::from_secs(1);
        let read = Arc::new(InventoryRead {
            warnings: vec![ReadWarning::EngineReadinessUnconfirmed {
                processes: vec!["python".to_owned()],
                detail: "the engine stayed quiet without progress evidence".to_owned(),
            }],
            ..InventoryRead::default()
        });
        let mut entries = InventoryEntries::default();
        entries.remember(selection(), Arc::clone(&read), end);
        assert!(Arc::ptr_eq(
            &entries.get(selection(), now).expect("retained"),
            &read
        ));
        assert!(entries.get(selection(), end).is_none());
    }

    #[test]
    fn unavailable_inventory_is_retried_on_the_same_publication() {
        let now = Instant::now();
        let end = now + std::time::Duration::from_secs(1);
        let unavailable = Arc::new(InventoryRead {
            warnings: vec![ReadWarning::EngineAnalysisUnavailable {
                language: None,
                detail: "the engine was still analyzing".to_owned(),
            }],
            partial: true,
            ..InventoryRead::default()
        });
        let mut entries = InventoryEntries::default();
        entries.remember(selection(), unavailable, end);
        assert!(entries.get(selection(), now).is_none());

        let ready = Arc::new(InventoryRead::default());
        entries.remember(selection(), Arc::clone(&ready), end);
        assert!(Arc::ptr_eq(
            &entries
                .get(selection(), end)
                .expect("retained ready answer"),
            &ready
        ));
    }

    #[test]
    fn complete_inventory_survives_the_request_deadline() {
        let now = Instant::now();
        let read = Arc::new(InventoryRead::default());
        let mut entries = InventoryEntries::default();
        entries.remember(selection(), Arc::clone(&read), now);
        assert!(Arc::ptr_eq(
            &entries.get(selection(), now).expect("retained"),
            &read
        ));
    }

    #[test]
    fn retained_records_evict_the_earlier_selection() {
        let now = Instant::now();
        let mut entries = InventoryEntries::default();
        entries.remember(
            selection(),
            Arc::new(InventoryRead {
                records: RETAINED_RECORDS_MAX - 1,
                ..InventoryRead::default()
            }),
            now,
        );
        let mut references = selection();
        references.calls = false;
        references.references = true;
        entries.remember(references, Arc::new(InventoryRead::default()), now);
        assert!(entries.get(selection(), now).is_none());
        assert!(entries.get(references, now).is_some());
    }
}
