//! Public addresses of graph records, held with the publication. The directory over a
//! record segment is built once and shared by every publication whose graph still reads
//! that segment, so a publication builds a directory over only the records it added.

use rift_core::SymbolRecord;
use rift_error::RiftError;
use rift_protocol::identity::SymbolAddress;
use rift_provider::NormalizedGraph;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

#[cfg(test)]
thread_local! {
    /// Records this thread projected into directories.
    pub(super) static PROJECTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Record offsets by public address, and the owners, by language, that have none.
#[derive(Debug, Default)]
pub(super) struct Directory {
    offsets: BTreeMap<SymbolAddress, Vec<usize>>,
    failures: BTreeMap<String, Vec<(usize, RiftError)>>,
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
            match rift_analysis::PackageAnalyzer::owner_address(owner) {
                Ok(address) => directory.offsets.entry(address).or_default().push(offset),
                // A document key names no public symbol, so no read can select it.
                Err(_) if !rift_analysis::PackageAnalyzer::has_public_address(owner) => {}
                Err(error) => directory
                    .failures
                    .entry(owner.language().name)
                    .or_default()
                    .push((offset, error)),
            }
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

    /// Current positions of the records `address` names, in position order.
    ///
    /// # Errors
    /// Returns the failure of a current owner in the address's language that has no
    /// public address.
    pub(in crate::workspace) fn positions(
        &self,
        graph: &NormalizedGraph,
        address: &SymbolAddress,
    ) -> Result<Vec<usize>, RiftError> {
        let directories = graph
            .record_segments()
            .iter()
            .zip(self.directories(graph))
            .map(|(records, directory)| directory.get_or_init(|| Directory::of(records)))
            .collect::<Vec<_>>();
        let language = address.language().name;
        for (segment, directory) in directories.iter().enumerate() {
            let failures = directory.failures.get(&language).into_iter().flatten();
            for (offset, error) in failures {
                if graph.record_position(segment, *offset).is_some() {
                    return Err(error.clone());
                }
            }
        }
        let mut positions = directories
            .iter()
            .enumerate()
            .flat_map(|(segment, directory)| {
                let offsets = directory.offsets.get(address).into_iter().flatten();
                offsets.filter_map(move |offset| graph.record_position(segment, *offset))
            })
            .collect::<Vec<_>>();
        positions.sort_unstable();
        Ok(positions)
    }
}
