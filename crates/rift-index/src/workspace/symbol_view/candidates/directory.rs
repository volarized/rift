//! Public addresses of graph records, held with the publication. The directory over a
//! record segment is built once and shared by every publication whose graph still reads
//! that segment, so a publication builds a directory over only the records it added.

use rift_core::SymbolRecord;
use rift_protocol::identity::SymbolAddress;
use rift_provider::NormalizedGraph;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock},
};

#[cfg(test)]
thread_local! {
    /// Records this thread projected into directories.
    pub(super) static PROJECTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Individual address lookups in the record directories.
    pub(super) static LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Record offsets by public address.
#[derive(Debug, Default)]
pub(super) struct Directory {
    offsets: BTreeMap<SymbolAddress, Vec<usize>>,
    /// Addresses for which one record position does not give every declaration.
    shared: BTreeSet<SymbolAddress>,
}

impl Directory {
    fn of(records: &[SymbolRecord]) -> Self {
        #[cfg(test)]
        PROJECTED.with(|projected| projected.set(projected.get() + records.len()));
        let mut directory = Self::default();
        for (offset, record) in records.iter().enumerate() {
            let Some(owner) = record.identity() else {
                continue;
            };
            let positions = directory.offsets.entry(owner.clone()).or_default();
            if positions.len() == 1 {
                directory.shared.insert(owner.clone());
            }
            positions.push(offset);
        }
        directory
    }
}

/// One record segment and the directory over it.
type Segment = (Arc<Vec<SymbolRecord>>, Arc<OnceLock<Directory>>);

/// Candidate read state of one publication: the addresses of the records in each record
/// segment its graph reads.
#[derive(Debug, Default)]
pub(in crate::workspace) struct CandidateReads {
    /// Directories the previous publication held over segments this one still reads.
    carried: Vec<Segment>,
    /// One directory per segment of this publication's graph, in segment order.
    pub(super) directories: OnceLock<Vec<Arc<OnceLock<Directory>>>>,
}

impl CandidateReads {
    fn directories(&self, graph: &NormalizedGraph) -> &[Arc<OnceLock<Directory>>] {
        self.directories.get_or_init(|| {
            graph
                .record_segments()
                .iter()
                .map(|segment| {
                    self.carried
                        .iter()
                        .find(|(held, _)| Arc::ptr_eq(held, segment))
                        .map_or_else(Arc::default, |(_, directory)| Arc::clone(directory))
                })
                .collect()
        })
    }

    /// The state of the publication that follows one holding `self` over `previous`.
    /// It shares the directory of each segment both graphs read.
    pub(in crate::workspace) fn after(
        &self,
        previous: &NormalizedGraph,
        current: &NormalizedGraph,
    ) -> Arc<Self> {
        let read = current.record_segments();
        let carried = previous
            .record_segments()
            .iter()
            .zip(self.directories(previous))
            .filter(|(segment, _)| read.iter().any(|now| Arc::ptr_eq(now, segment)))
            .map(|(segment, directory)| (Arc::clone(segment), Arc::clone(directory)))
            .collect();
        Arc::new(Self {
            carried,
            directories: OnceLock::new(),
        })
    }

    /// Builds the directory of every segment `graph` reads that has none yet.
    pub(in crate::workspace) fn prepare(&self, graph: &NormalizedGraph) {
        for (records, directory) in graph.record_segments().iter().zip(self.directories(graph)) {
            directory.get_or_init(|| Directory::of(records));
        }
    }

    /// Whether every segment of this publication's graph has its directory.
    pub(in crate::workspace) fn is_prepared(&self) -> bool {
        self.directories.get().is_some_and(|directories| {
            let mut directories = directories.iter();
            directories.all(|directory| directory.get().is_some())
        })
    }

    /// The addresses with several records when one segment holds the graph.
    /// With several segments an address can also have records in another segment.
    pub(super) fn shared(&self, graph: &NormalizedGraph) -> Option<&BTreeSet<SymbolAddress>> {
        let [records] = graph.record_segments() else {
            return None;
        };
        let directory = self.directories(graph).first()?;
        Some(&directory.get_or_init(|| Directory::of(records)).shared)
    }

    /// Current positions of the records `address` names, in position order.
    pub(in crate::workspace) fn positions(
        &self,
        graph: &NormalizedGraph,
        address: &SymbolAddress,
    ) -> Vec<usize> {
        #[cfg(test)]
        LOOKUPS.set(LOOKUPS.get() + 1);
        let directories = graph
            .record_segments()
            .iter()
            .zip(self.directories(graph))
            .map(|(records, directory)| directory.get_or_init(|| Directory::of(records)))
            .collect::<Vec<_>>();
        let mut positions = directories
            .iter()
            .enumerate()
            .flat_map(|(segment, directory)| {
                let offsets = directory.offsets.get(address).into_iter().flatten();
                offsets.filter_map(move |offset| graph.record_position(segment, *offset))
            })
            .collect::<Vec<_>>();
        positions.sort_unstable();
        positions
    }
}
