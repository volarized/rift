//! Captured uses at the addresses reads ask for, read from the files that hold those uses.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use rift_core::SourceUnitId;
use rift_error::RiftError;
use rift_index::PublicationEnd;
use rift_protocol::occurrence::StoredOccurrence;
use rift_protocol::read::{SymbolAddress, TraversalDirection};
use rift_protocol::symbol_read::{SymbolReadErrorContext, SymbolUnavailableReason};

use super::ReadService;
use super::captured::{CapturedEdge, CapturedEdges};

/// Occurrence records a snapshot holds between its address reads. A read that would hold more
/// lets go of the ones before it, which the next read of their address reads again.
const HELD_RECORDS_MAX: usize = 20_000;

/// The captured uses one address owns, or the ones that reach it.
#[derive(Debug)]
pub struct AddressUses {
    records: Vec<StoredOccurrence>,
    edges: Vec<CapturedEdge>,
}

impl AddressUses {
    /// The uses as candidate-bound records.
    #[must_use]
    pub fn records(&self) -> &[StoredOccurrence] {
        &self.records
    }

    /// The uses as edges between symbols, in the order [`CapturedEdges`] gives them.
    #[must_use]
    pub fn edges(&self) -> &[CapturedEdge] {
        &self.edges
    }
}

/// The captured edges that leave one address, or that reach it.
#[derive(Debug)]
pub enum AddressEdges<'read> {
    /// Selected from every edge of the snapshot, which it holds already.
    Whole(Vec<&'read CapturedEdge>),
    /// Read for the address alone.
    Read(Arc<AddressUses>),
}

impl AddressEdges<'_> {
    /// The edges, in the order [`CapturedEdges`] gives them.
    #[must_use]
    pub fn list(&self) -> Vec<&CapturedEdge> {
        match self {
            Self::Whole(edges) => edges.clone(),
            Self::Read(uses) => uses.edges.iter().collect(),
        }
    }
}

/// The captured uses one snapshot read so far.
#[derive(Debug, Default)]
pub(super) struct HeldEdges {
    /// Every captured edge, once a read needs all of them.
    pub(super) whole: OnceLock<CapturedEdges>,
    /// Whose turn it is to assemble `whole`.
    pub(super) assembly: Arc<tokio::sync::Mutex<()>>,
    adjacent: Mutex<Adjacent>,
}

#[derive(Debug, Default)]
struct Adjacent {
    uses: BTreeMap<(TraversalDirection, SymbolAddress), Arc<AddressUses>>,
    /// Records `uses` holds.
    records: usize,
    /// The module that owns the module-scope uses of a file, for each file asked for.
    modules: BTreeMap<SourceUnitId, Option<SymbolAddress>>,
}

impl Adjacent {
    fn hold(
        &mut self,
        direction: TraversalDirection,
        read: &BTreeMap<SymbolAddress, Arc<AddressUses>>,
    ) {
        let records = read.values().map(|uses| uses.records.len()).sum::<usize>();
        if self.records.saturating_add(records) > HELD_RECORDS_MAX {
            self.uses.clear();
            self.records = 0;
        }
        for (address, uses) in read {
            let key = (direction, address.clone());
            // Another read can have held the same address meanwhile.
            if self.uses.insert(key, Arc::clone(uses)).is_none() {
                self.records = self.records.saturating_add(uses.records.len());
            }
        }
    }
}

impl HeldEdges {
    fn adjacent(&self) -> MutexGuard<'_, Adjacent> {
        self.adjacent.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ReadService {
    /// The captured uses each of `addresses` owns (`Out`), or the ones that reach it (`In`).
    ///
    /// The read goes over the files that state those uses, each once for all `addresses`, so
    /// its cost follows the uses of the addresses and not the size of the project.
    ///
    /// # Errors
    /// Returns the context failure and a refused record read.
    pub fn adjacent_uses(
        &self,
        addresses: &BTreeSet<SymbolAddress>,
        direction: TraversalDirection,
    ) -> Result<BTreeMap<SymbolAddress, Arc<AddressUses>>, RiftError> {
        let mut found = BTreeMap::new();
        let mut missing = Vec::new();
        {
            let held = self.captured_edges.adjacent();
            for address in addresses {
                match held.uses.get(&(direction, address.clone())) {
                    Some(uses) => {
                        found.insert(address.clone(), Arc::clone(uses));
                    }
                    None => missing.push(address.clone()),
                }
            }
        }
        if missing.is_empty() {
            return Ok(found);
        }
        let mut records = self
            .index
            .adjacent_records(&self.local_context()?, &missing, direction)
            .map_err(refused)?;
        let owner_of = |target: &SymbolAddress| self.index.external_target_owner(target);
        self.select_runtime_releases(&mut records, &owner_of, &|| false)
            .map_err(|end| match end {
                PublicationEnd::Unavailable(reason) => refused(reason),
                PublicationEnd::Cancelled => rift_error::errors::server::read_cancelled().error(),
            })?;
        let mut by_address = missing
            .into_iter()
            .map(|address| (address, Vec::new()))
            .collect::<BTreeMap<_, _>>();
        for record in records {
            let address = match direction {
                TraversalDirection::Out => {
                    record.owner.as_ref().map(|owner| &owner.candidate.owner)
                }
                TraversalDirection::In => Some(&record.target.candidate.owner),
            };
            if let Some(uses) = address.and_then(|address| by_address.get_mut(address)) {
                uses.push(record);
            }
        }
        let mut read = BTreeMap::new();
        for (address, records) in by_address {
            let edges = self.edges_of(&records)?.into_edges();
            read.insert(address, Arc::new(AddressUses { records, edges }));
        }
        self.captured_edges.adjacent().hold(direction, &read);
        found.extend(read);
        Ok(found)
    }

    /// The captured edges that leave `address` (`Out`), or that reach it (`In`): those
    /// [`Self::edges`] holds for it, read for this address alone while the snapshot has not
    /// read every edge.
    ///
    /// # Errors
    /// Returns the context failure and a refused record read.
    pub fn edges_at(
        &self,
        address: &SymbolAddress,
        direction: TraversalDirection,
    ) -> Result<AddressEdges<'_>, RiftError> {
        if let Some(edges) = self.captured_edges.whole.get() {
            return Ok(AddressEdges::Whole(match direction {
                TraversalDirection::Out => edges.outgoing(address),
                TraversalDirection::In => edges.incoming(address),
            }));
        }
        let asked = BTreeSet::from([address.clone()]);
        let mut read = self.adjacent_uses(&asked, direction)?;
        Ok(match read.remove(address) {
            Some(uses) => AddressEdges::Read(uses),
            None => AddressEdges::Whole(Vec::new()),
        })
    }

    /// The module that owns the module-scope uses of the file `unit`.
    pub(crate) fn unit_module(
        &self,
        unit: &SourceUnitId,
    ) -> Result<Option<SymbolAddress>, RiftError> {
        if let Some(edges) = self.captured_edges.whole.get() {
            return Ok(edges.edge_module(unit).cloned());
        }
        if let Some(module) = self.captured_edges.adjacent().modules.get(unit) {
            return Ok(module.clone());
        }
        let records = self
            .index
            .unit_records(&self.local_context()?, unit)
            .map_err(refused)?;
        let module = CapturedEdges::new(self.index(), &records)?
            .edge_module(unit)
            .cloned();
        let mut held = self.captured_edges.adjacent();
        held.modules.insert(unit.clone(), module.clone());
        Ok(module)
    }

    /// `records` as edges, each with the owner of a target outside the project.
    fn edges_of(&self, records: &[StoredOccurrence]) -> Result<CapturedEdges, RiftError> {
        let mut edges = CapturedEdges::new(self.index(), records)?;
        let owners = edges
            .edges()
            .map(CapturedEdge::to)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|target| Some((target.clone(), self.external_target_owner(target)?)))
            .collect::<BTreeMap<_, _>>();
        edges.retain_target_owners(&owners);
        Ok(edges)
    }
}

fn refused(reason: SymbolUnavailableReason) -> RiftError {
    reason.read_error(
        "edges",
        &SymbolReadErrorContext::new("captured occurrence records"),
    )
}
