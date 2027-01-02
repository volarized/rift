use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use rift_index::ProviderClaims;
use rift_protocol::index::StoredEdge;
use rift_protocol::read::{SourceAddress, SymbolAddress};

use super::super::super::installed::InstalledRecords;
use super::super::inventory::{EngineInventoryCache, InventoryRead};
use super::{Held, Record};
use crate::server::ResolvedWorkspace;

pub(in crate::server) struct Checked {
    pub(super) selected: Vec<Arc<Held>>,
    pub(super) publication: u64,
}

impl Checked {
    /// No lock is held here. A shared physical capture is checked once per question.
    pub(in crate::server) fn current(mut self, checked: &SourceChecks) -> Self {
        self.selected
            .retain(|held| checked.current(&held.record.files));
        self
    }

    pub(in crate::server) fn records(&self) -> impl Iterator<Item = &Arc<Record>> {
        self.selected.iter().map(|held| &held.record)
    }

    pub(in crate::server) fn claims(&self) -> ProviderClaims {
        let mut answer = ProviderClaims::default();
        for held in &self.selected {
            let record = &held.record;
            answer
                .declared
                .push((record.address.clone(), record.source.clone()));
            if held.publication == self.publication {
                answer.rows.extend(held.claims.iter().cloned());
            }
        }
        if !answer.rows.is_empty() {
            rift_tracing::debug!(
                component = "edges",
                "incoming installed edges include claims retained from earlier questions, not all project callers"
            );
        }
        for row in &answer.rows {
            answer.coverage.insert(row.provider, false);
        }
        answer
    }
}

#[derive(Clone, Debug)]
pub(super) struct Offered {
    pub(super) record: Option<Arc<Record>>,
    pub(super) claims: Vec<StoredEdge>,
}

/// Compact records offered by this question, committed only for the printed answer. Each
/// group names the cache of the publication it was read from: a question can begin before
/// the dependency context is known and go on with the publication that knows it.
#[derive(Debug, Default)]
pub(crate) struct EngineTargetReads {
    offered: Mutex<Vec<(Arc<EngineInventoryCache>, Vec<Offered>)>>,
    checks: Arc<SourceChecks>,
}

type SourceCheck = (Arc<InstalledRecords>, Arc<OnceLock<bool>>);

#[derive(Debug, Default)]
pub(in crate::server) struct SourceChecks(Mutex<BTreeMap<usize, SourceCheck>>);

impl SourceChecks {
    fn current(&self, files: &Arc<InstalledRecords>) -> bool {
        let key = Arc::as_ptr(files) as usize;
        let cell = {
            let mut checked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((_, cell)) = checked.get(&key) {
                Arc::clone(cell)
            } else {
                let cell = checked
                    .values()
                    .find(|(held, _)| held.same(files))
                    .map_or_else(|| Arc::new(OnceLock::new()), |(_, cell)| Arc::clone(cell));
                checked.insert(key, (Arc::clone(files), Arc::clone(&cell)));
                cell
            }
        };
        *cell.get_or_init(|| files.current())
    }
}

impl EngineTargetReads {
    pub(in crate::server) fn checks() -> Arc<SourceChecks> {
        crate::server::ANSWER_READS
            .try_with(|reads| Arc::clone(&reads.targets.checks))
            .unwrap_or_default()
    }

    pub(in crate::server::candidates::graph_query::edges) fn offer(
        resolved: &ResolvedWorkspace,
        read: &InventoryRead,
    ) {
        let mut incoming = BTreeMap::<_, Vec<_>>::new();
        for row in read
            .edge_facts
            .iter()
            .chain(read.calls.values().flat_map(|calls| calls.edges.iter()))
        {
            incoming.entry(&row.to).or_default().push(row);
        }
        let published = read.published.values().flatten().cloned().map(Some);
        let offered = read
            .installed
            .values()
            .chain(read.installed_witnesses.values().flatten())
            .map(|target| Record::of(target).map(Arc::new))
            .chain(published)
            .map(|record| {
                let claims = record.as_ref().map_or_else(Vec::new, |record| {
                    let rows = incoming.get(&record.address).into_iter().flatten().copied();
                    rows.filter(|row| record.is_target_of(row))
                        .cloned()
                        .collect()
                });
                Offered { record, claims }
            })
            .collect::<Vec<_>>();
        if offered.is_empty() {
            return;
        }
        let cache = Arc::clone(&resolved.published.engine_inventory);
        let _ = crate::server::ANSWER_READS.try_with(|reads| {
            reads
                .targets
                .offered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((cache, offered));
        });
    }

    pub(in crate::server) fn printed(printed: &[(SymbolAddress, Option<SourceAddress>)]) {
        let _ = crate::server::ANSWER_READS.try_with(|reads| {
            let offered = reads
                .targets
                .offered
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (cache, offered) in offered.iter() {
                cache.targets.remember(offered, printed);
            }
        });
    }
}
