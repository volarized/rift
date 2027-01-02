//! Small installed-target records shared across project publications.

use super::super::installed::{InstalledRecords, InstalledTarget};
use super::targets::NamedTarget;
use rift_protocol::index::StoredEdge;
use rift_protocol::read::{SourceAddress, SourceUnitSpan, SymbolAddress};
use rift_protocol::revision::Revision;
use rift_protocol::symbol_read::{SymbolBinding, SymbolCandidatesParams};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

mod question;
mod store;
pub(in crate::server) use question::Checked;
pub(crate) use question::EngineTargetReads;
use question::Offered;
pub(in crate::server::candidates::graph_query) use question::{QuerySources, QueryTargets};

const RECORDS_MAX: usize = 200_000;
// Keep at most one sixty-fourth of process memory and at most 64 MiB.
const BYTES_MAX: usize = 64 << 20;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Key(SymbolAddress, Revision, SourceAddress, u64, u64, PathBuf);

/// No source bytes are retained. The admitted root and physical stat records let the
/// existing bounded package analyses read the declaration again without an engine request.
#[derive(Clone, Debug)]
pub(in crate::server) struct Record {
    pub(in crate::server) address: SymbolAddress,
    pub(in crate::server) callee: rift_server::PackageCallee,
    pub(in crate::server) revision: Revision,
    pub(in crate::server) source: SourceAddress,
    pub(in crate::server) files: Arc<InstalledRecords>,
    /// Whether the global index named the declaration. `files` then holds the installed file
    /// of the engine's position alone, and no analysis of it was made.
    pub(in crate::server) is_published: bool,
}

/// The source address of `span`.
fn address_of(span: &SourceUnitSpan) -> Option<SourceAddress> {
    span.unit.with_range(span.range.clone()).ok()
}

impl Record {
    fn of(target: &InstalledTarget) -> Option<Self> {
        let files = Arc::clone(target.records.as_ref()?);
        if !files.checkable() {
            return None;
        }
        Some(Self {
            address: target.id().clone(),
            callee: target.callee.clone(),
            revision: target.revision.clone(),
            source: address_of(&target.target_source)?,
            files,
            is_published: false,
        })
    }

    /// The declaration the global index named for `callee`, whose installed file is `files`.
    pub(super) fn published(
        callee: rift_server::PackageCallee,
        named: NamedTarget,
        files: Arc<InstalledRecords>,
    ) -> Option<Self> {
        Some(Self {
            address: named.id,
            callee,
            revision: named.revision,
            source: address_of(named.contribution.as_ref()?)?,
            files,
            is_published: true,
        })
    }

    /// Whether `edge` ends at this declaration.
    fn is_target_of(&self, edge: &StoredEdge) -> bool {
        edge.target_revision.as_ref() == Some(&self.revision)
            && edge.target_source.as_ref().and_then(address_of).as_ref() == Some(&self.source)
    }

    fn key(&self) -> Key {
        let range = self.source.range();
        Key(
            self.address.clone(),
            self.revision.clone(),
            self.source.without_range(),
            range.map_or(0, |range| range.start),
            range.map_or(0, |range| range.end),
            self.files
                .first_path()
                .unwrap_or_else(|| std::path::Path::new(""))
                .to_path_buf(),
        )
    }

    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.callee.retained_bytes())
            .saturating_add(rift_protocol::retained_bytes([&self.address]))
            .saturating_add(rift_protocol::retained_bytes([&self.revision]))
            .saturating_add(rift_protocol::retained_bytes([&self.source]))
            .saturating_add(self.files.retained_bytes())
    }

    fn accepts(&self, request: &SymbolCandidatesParams) -> bool {
        self.address == request.fqdn
            && request
                .revision
                .as_ref()
                .is_none_or(|revision| revision == &self.revision)
            && request.source.as_ref().is_none_or(|source| {
                SymbolCandidatesParams::accepts_selected_source(source, &self.source)
            })
            && request.binding.as_ref().is_none_or(SymbolBinding::is_empty)
    }
}

#[derive(Clone, Debug)]
struct Held {
    record: Arc<Record>,
    claims: Vec<StoredEdge>,
    publication: u64,
    order: u64,
    bytes: usize,
}

#[derive(Debug, Default)]
struct Entries {
    records: BTreeMap<Key, Arc<Held>>,
    oldest: BTreeMap<u64, Key>,
    by_address: BTreeMap<SymbolAddress, BTreeSet<Key>>,
    by_source: BTreeMap<SourceAddress, BTreeSet<Key>>,
    count: usize,
    bytes: usize,
    order: u64,
    /// The latest publication that shares these records.
    publication: u64,
    logged_bound: bool,
    logged_capture: bool,
    bounds: Option<(usize, usize)>,
}

/// Project edits copy these two pointers. The declaration store survives; claims are
/// eligible only under the publication that collected them. A configuration change
/// constructs a fresh store. Old whole targets leave in insertion order at either bound.
#[derive(Clone, Debug, Default)]
pub(in crate::server) struct RetainedTargets {
    entries: Arc<Mutex<Entries>>,
    /// Counts up over the publications that share `entries`.
    publication: u64,
}

impl RetainedTargets {
    pub(in crate::server) fn bound(&self, memory: u64) {
        let bytes = BYTES_MAX.min(usize::try_from(memory / 64).unwrap_or(usize::MAX));
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.bounds = Some((RECORDS_MAX, bytes));
        while entries.bytes > bytes && entries.release_oldest() {}
    }

    pub(in crate::server) fn release_oldest(&self) -> bool {
        self.entries
            .try_lock()
            .is_ok_and(|mut entries| entries.release_oldest())
    }

    pub(in crate::server) fn next_publication(&self) -> Self {
        rift_tracing::debug!(
            component = "edges",
            "project publication changed; retained incoming claims no longer apply"
        );
        let publication = {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            entries.publication = entries.publication.saturating_add(1);
            entries.publication
        };
        Self {
            entries: Arc::clone(&self.entries),
            publication,
        }
    }

    fn remember(&self, offered: &[Offered], printed: &[(SymbolAddress, Option<SourceAddress>)]) {
        let mut ends = BTreeMap::<&SymbolAddress, BTreeSet<Option<&SourceAddress>>>::new();
        for (address, source) in printed {
            ends.entry(address).or_default().insert(source.as_ref());
        }
        let chosen = offered
            .iter()
            .filter(|offered| {
                offered.record.as_ref().is_none_or(|record| {
                    ends.get(&record.address).is_some_and(|sources| {
                        sources.contains(&None)
                            || sources.contains(&Some(&record.source))
                            || sources.contains(&Some(&record.source.without_range()))
                    })
                })
            })
            .collect::<Vec<_>>();
        if chosen.is_empty() {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let limits = (RECORDS_MAX, BYTES_MAX);
        let limits = entries.bounds.unwrap_or(limits);
        for offered in chosen {
            let Some(record) = &offered.record else {
                if !entries.logged_capture {
                    entries.logged_capture = true;
                    rift_tracing::debug!(
                        component = "edges",
                        "an installed capture has no verifiable source and is not retained"
                    );
                }
                continue;
            };
            entries.insert(
                record,
                &offered.claims,
                self.publication,
                limits.0,
                limits.1,
            );
        }
    }

    /// The nearest printed names of the same library module. The caller checks their
    /// sources after the lock is released, as for an exact match.
    pub(in crate::server) fn nearby(
        &self,
        request: &SymbolCandidatesParams,
    ) -> Vec<SymbolCandidatesParams> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.by_address.contains_key(&request.fqdn) {
            return Vec::new();
        }
        let Some((module, _)) = request.fqdn.as_str().split_once('#') else {
            return Vec::new();
        };
        let prefix = format!("{module}#");
        let Ok(start) = SymbolAddress::parse(module) else {
            return Vec::new();
        };
        let names = entries
            .by_address
            .range((std::ops::Bound::Excluded(start), std::ops::Bound::Unbounded))
            .map(|(address, _)| address)
            .take_while(|address| address.as_str().starts_with(&prefix))
            .cloned()
            .collect::<Vec<_>>();
        drop(entries);
        rift_server::ReadService::closest_in_module(&request.fqdn, names.iter())
            .into_iter()
            .map(|name| SymbolCandidatesParams {
                fqdn: name.clone(),
                ..request.clone()
            })
            .collect()
    }

    /// Clone under the lock only. Callers validate returned source sets in a read worker.
    pub(in crate::server) fn select(&self, requests: &[SymbolCandidatesParams]) -> Checked {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let mut selected = BTreeMap::new();
        for request in requests {
            for key in entries.by_address.get(&request.fqdn).into_iter().flatten() {
                if let Some(held) = entries
                    .records
                    .get(key)
                    .filter(|held| held.record.accepts(request))
                {
                    selected.insert(key.clone(), Arc::clone(held));
                }
            }
        }
        Checked {
            targets: self.clone(),
            selected: selected.into_values().collect(),
            publication: self.publication,
        }
    }

    pub(in crate::server) fn flow(
        &self,
        params: &rift_protocol::mcp_flows::FlowsToolParams,
    ) -> Checked {
        use rift_protocol::mcp_flows::FlowEndpoint;
        let mut requests = Vec::new();
        let mut sources = Vec::new();
        for endpoint in [&params.from, &params.to] {
            match endpoint {
                FlowEndpoint::Symbol(symbol) => {
                    requests.push(super::claims::flow_request(symbol.clone()));
                }
                FlowEndpoint::Selection(selected) => {
                    let mut request = super::claims::flow_request(selected.fqdn.clone());
                    request.source.clone_from(&selected.source);
                    request.binding.clone_from(&selected.binding);
                    requests.push(request);
                }
                FlowEndpoint::Source(source) => {
                    sources.push(source);
                }
            }
        }
        let mut checked = self.select(&requests);
        for source in sources {
            checked.selected.extend(self.at_source(source).selected);
        }
        let selected = checked
            .selected
            .into_iter()
            .map(|held| (held.record.key(), held))
            .collect::<BTreeMap<_, _>>();
        checked.selected = selected.into_values().collect();
        checked
    }

    pub(in crate::server) fn at_source(&self, source: &SourceAddress) -> Checked {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let selected = entries
            .by_source
            .get(&source.without_range())
            .into_iter()
            .flatten()
            .filter_map(|key| entries.records.get(key))
            .filter(|held| {
                SymbolCandidatesParams::accepts_selected_source(source, &held.record.source)
            })
            .cloned()
            .collect();
        Checked {
            targets: self.clone(),
            selected,
            publication: self.publication,
        }
    }
}

#[cfg(test)]
mod tests;
