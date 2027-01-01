use rift_error::{RiftError, errors};
use rift_search::sparql::QueryCancellation;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use rift_index::ProviderClaims;
use rift_protocol::index::StoredEdge;
use rift_protocol::read::{SourceAddress, SymbolAddress};

use super::super::super::installed::InstalledRecords;
use super::super::inventory::InventoryRead;
use super::{Held, Record, RetainedTargets};
use crate::server::ResolvedWorkspace;

pub(in crate::server) struct Checked {
    pub(super) targets: RetainedTargets,
    pub(super) selected: Vec<Arc<Held>>,
    pub(super) publication: u64,
}

impl Checked {
    /// No lock is held here. A shared physical capture is checked once per question.
    pub(in crate::server) fn current(mut self, checked: &SourceChecks) -> Self {
        self.selected.retain(|held| {
            if checked.current(&held.record.files) {
                return true;
            }
            // A new publication may already have replaced this record during validation.
            if held.record.files.embedded() {
                let key = held.record.key();
                let mut entries = self
                    .targets
                    .entries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if entries
                    .records
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, held))
                {
                    entries.remove(&key);
                }
            }
            false
        });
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
    offered: Mutex<Vec<(RetainedTargets, Vec<Offered>)>>,
    query: Mutex<Option<QuerySources>>,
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
        read: &Arc<InventoryRead>,
    ) {
        // Search has not evaluated its projection or slice yet. Pass only
        // shared handles to the worker until the answer is known.
        if crate::server::ANSWER_READS
            .try_with(|reads| {
                let mut query = reads
                    .targets
                    .query
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let Some(query) = query.as_mut() else {
                    return false;
                };
                query.0.push((
                    resolved.published.engine_inventory.targets.clone(),
                    Arc::clone(read),
                ));
                true
            })
            .unwrap_or(false)
        {
            return;
        }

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
        let targets = resolved.published.engine_inventory.targets.clone();
        let _ = crate::server::ANSWER_READS.try_with(|reads| {
            reads
                .targets
                .offered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((targets, offered));
        });
    }

    pub(in crate::server) fn printed(printed: &[(SymbolAddress, Option<SourceAddress>)]) {
        let _ = crate::server::ANSWER_READS.try_with(|reads| {
            let offered = reads
                .targets
                .offered
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (targets, offered) in offered.iter() {
                targets.remember(offered, printed);
            }
        });
    }
}

/// Only shared inventory handles cross from acquisition to the query worker.
#[derive(Debug, Default)]
pub(in crate::server::candidates::graph_query) struct QuerySources(
    Vec<(RetainedTargets, Arc<InventoryRead>)>,
);

impl QuerySources {
    pub(in crate::server::candidates::graph_query) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(in crate::server::candidates::graph_query) fn begin() {
        let _ = crate::server::ANSWER_READS.try_with(|reads| {
            *reads
                .targets
                .query
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(Self::default());
        });
    }

    pub(in crate::server::candidates::graph_query) fn take() -> Self {
        crate::server::ANSWER_READS
            .try_with(|reads| {
                reads
                    .targets
                    .query
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    }

    pub(in crate::server::candidates::graph_query) fn select(
        self,
        addresses: &BTreeSet<SymbolAddress>,
        token: &QueryCancellation,
    ) -> Result<QueryTargets, RiftError> {
        let mut selected = QueryTargets::default();
        if addresses.is_empty() {
            return Ok(selected);
        }
        for (targets, read) in self.0 {
            let mut offered = Vec::new();
            let mut positions = BTreeMap::<SymbolAddress, Vec<usize>>::new();
            for address in addresses {
                if token.is_cancelled() {
                    return errors::search::query_cancelled().fail();
                }
                let installed = read
                    .installed
                    .get(address)
                    .into_iter()
                    .chain(read.installed_witnesses.get(address).into_iter().flatten())
                    .filter_map(|target| Record::of(target).map(Arc::new));
                let published = read.published.get(address).into_iter().flatten().cloned();
                for record in installed.chain(published) {
                    positions
                        .entry(record.address.clone())
                        .or_default()
                        .push(offered.len());
                    offered.push(Offered {
                        record: Some(record),
                        claims: Vec::new(),
                    });
                }
            }
            if offered.is_empty() {
                continue;
            }
            for row in read
                .edge_facts
                .iter()
                .chain(read.calls.values().flat_map(|calls| calls.edges.iter()))
            {
                if token.is_cancelled() {
                    return errors::search::query_cancelled().fail();
                }
                for &index in positions.get(&row.to).into_iter().flatten() {
                    let target = &mut offered[index];
                    if target
                        .record
                        .as_ref()
                        .is_some_and(|record| record.is_target_of(row))
                    {
                        target.claims.push(row.clone());
                    }
                }
            }
            selected.0.push(Witnesses {
                store: Arc::downgrade(&targets.entries),
                publication: targets.publication,
                offered,
            });
        }
        Ok(selected)
    }
}

/// A view must not keep an old configuration's store alive.
#[derive(Debug, Default)]
pub(in crate::server::candidates::graph_query) struct QueryTargets(Vec<Witnesses>);

#[derive(Debug)]
struct Witnesses {
    store: Weak<Mutex<super::Entries>>,
    publication: u64,
    offered: Vec<Offered>,
}

impl QueryTargets {
    pub(in crate::server::candidates::graph_query) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(in crate::server::candidates::graph_query) fn bytes(&self) -> usize {
        let groups = self
            .0
            .capacity()
            .saturating_mul(std::mem::size_of::<Witnesses>());
        self.0.iter().fold(
            std::mem::size_of::<Self>().saturating_add(groups),
            |bytes, group| {
                let bytes = bytes.saturating_add(
                    group
                        .offered
                        .capacity()
                        .saturating_mul(std::mem::size_of::<Offered>()),
                );
                group.offered.iter().fold(bytes, |bytes, offered| {
                    bytes
                        .saturating_add(offered.record.as_ref().map_or(0, |record| record.bytes()))
                        .saturating_add(rift_protocol::retained_bytes(&offered.claims))
                        .saturating_add(
                            offered
                                .claims
                                .capacity()
                                .saturating_mul(std::mem::size_of::<StoredEdge>()),
                        )
                })
            },
        )
    }

    pub(in crate::server::candidates::graph_query) fn printed(
        &self,
        printed: &[(SymbolAddress, Option<SourceAddress>)],
        active: Option<&RetainedTargets>,
    ) {
        for group in &self.0 {
            let Some(entries) = group.store.upgrade() else {
                continue;
            };
            if active.is_some_and(|active| !Arc::ptr_eq(&active.entries, &entries)) {
                continue;
            }
            let targets = RetainedTargets {
                entries,
                publication: group.publication,
            };
            targets.remember(&group.offered, printed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::candidates::graph_query::tests::dependency_inventory::retained_targets;
    use crate::server::{RiftMcp, StoreRead};

    #[tokio::test]
    async fn only_answer_addresses_retain_records_and_views_release_the_store()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        retained_targets::workspace(&root, false)?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        server.start_fixture_python().await?;
        retained_targets::edges(&server, "rift://symbol/python/app#hello", "out").await?;
        let published = server
            .published_workspace(
                crate::server::wire::ErrorPhase::Read,
                server.request_deadline().await,
                StoreRead::Unread,
            )
            .await?;
        let request = serde_json::from_value(
            serde_json::json!({"fqdn":"rift://symbol/python/greeting/core#greet"}),
        )?;
        let selected = published
            .published
            .engine_inventory
            .targets
            .select(&[request]);
        let record = Arc::clone(selected.records().next().ok_or("engine record")?);
        let mut other = (*record).clone();
        other.address = SymbolAddress::parse("rift://symbol/python/greeting/core#hidden")?;
        let mut read = InventoryRead::default();
        read.published
            .insert(other.address.clone(), vec![Arc::new(other)]);
        read.published
            .insert(record.address.clone(), vec![Arc::clone(&record)]);
        let read = Arc::new(read);
        let store = RetainedTargets::default();
        let weak = Arc::downgrade(&store.entries);
        let sources = || QuerySources(vec![(store.clone(), Arc::clone(&read))]);
        let token = QueryCancellation::new();
        assert!(sources().select(&BTreeSet::new(), &token)?.is_empty());
        let targets = sources().select(&BTreeSet::from([record.address.clone()]), &token)?;
        assert_eq!(targets.0[0].offered.len(), 1);
        let page = [(record.address.clone(), None)];
        targets.printed(&page, Some(&RetainedTargets::default()));
        assert!(!store.release_oldest());
        targets.printed(&page, Some(&store));
        assert!(store.release_oldest());
        drop(store);
        assert!(weak.upgrade().is_none());
        targets.printed(&page, None);
        server.engine_pool().await.shutdown().await;
        Ok(())
    }
}
