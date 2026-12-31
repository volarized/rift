//! Public addresses of graph records, held with the publication. The directory over a
//! record segment is built once and shared by every publication whose graph still reads
//! that segment, so a publication builds a directory over only the records it added.

use rift_core::SymbolRecord;
use rift_protocol::identity::SymbolAddress;
use rift_provider::NormalizedGraph;
use std::{
    collections::BTreeSet,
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
    // The segment already owns the addresses. Keep just their positions.
    offsets: Box<[usize]>,
    /// Addresses for which one record position does not give every declaration.
    shared: BTreeSet<SymbolAddress>,
}

impl Directory {
    fn of(records: &[SymbolRecord]) -> Self {
        #[cfg(test)]
        PROJECTED.with(|projected| projected.set(projected.get() + records.len()));
        let mut offsets = (0..records.len())
            .filter(|&i| records[i].identity().is_some())
            .collect::<Vec<_>>();
        let owner = |i: usize| records[i].identity().expect("named record");
        offsets.sort_unstable_by_key(|&i| owner(i));
        let shared = offsets
            .windows(2)
            .filter_map(|pair| {
                let address = owner(pair[0]);
                (owner(pair[1]) == address).then(|| address.clone())
            })
            .collect();
        Self {
            offsets: offsets.into_boxed_slice(),
            shared,
        }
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
        let mut positions = Vec::new();
        for (segment, (records, directory)) in graph
            .record_segments()
            .iter()
            .zip(self.directories(graph))
            .enumerate()
        {
            let offsets = &directory.get_or_init(|| Directory::of(records)).offsets;
            let owner = |i: usize| records[i].identity().expect("named record");
            let first = offsets.partition_point(|&i| owner(i) < address);
            for &offset in &offsets[first..] {
                if owner(offset) != address {
                    break;
                }
                positions.extend(graph.record_position(segment, offset));
            }
        }
        positions.sort_unstable();
        positions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_offset_per_record_suffices_for_the_address_directory() {
        let root = tempfile::tempdir().expect("workspace");
        let source = (0..256)
            .map(|id| format!("export function item{id}() {{}}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(root.path().join("a.ts"), source).expect("source");
        let index = crate::WorkspaceIndex::build(
            root.path(),
            crate::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("index");
        let graph = index.own_graph();
        let records = &graph.record_segments()[0];
        assert!(records.iter().filter(|r| r.identity().is_some()).count() >= 256);
        let reads = CandidateReads::default();
        reads.prepare(graph);
        let directory = reads.directories(graph)[0].get().expect("prepared");
        let bytes = rift_protocol::retained_bytes([&directory.offsets]);
        let budget = std::mem::size_of::<usize>() * records.len()
            + std::mem::size_of_val(&directory.offsets);
        assert!(
            bytes <= budget,
            "{bytes} bytes for {} records",
            records.len()
        );
        for (position, record) in records.iter().enumerate() {
            if let Some(address) = record.identity() {
                assert!(reads.positions(graph, address).contains(&position));
            }
        }
    }
}
