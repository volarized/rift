//! Public addresses of graph records, held with the publication. The directory over a
//! record root is built once and shared by every publication carrying that root; each
//! publication builds a directory over only the records it added.

use rift_core::SymbolRecord;
use rift_error::RiftError;
use rift_protocol::identity::SymbolAddress;
use rift_provider::NormalizedGraph;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

use super::super::super::SymbolDeclarations;

/// Record offsets by public address, and the owners, by language, that have none.
#[derive(Debug, Default)]
pub(super) struct Directory {
    offsets: BTreeMap<SymbolAddress, Vec<usize>>,
    failures: BTreeMap<String, Vec<(usize, RiftError)>>,
}

impl Directory {
    fn of(records: &[SymbolRecord]) -> Self {
        let mut directory = Self::default();
        for (offset, record) in records.iter().enumerate() {
            let Some(owner) = record.identity() else {
                continue;
            };
            match rift_analysis::PackageAnalyzer::owner_address(owner) {
                Ok(address) => directory.offsets.entry(address).or_default().push(offset),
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

/// Candidate read state of one publication: record addresses and declaration coverage.
#[derive(Debug, Default)]
pub(in crate::workspace) struct CandidateReads {
    pub(super) root: Arc<OnceLock<Directory>>,
    added: OnceLock<Directory>,
    coverage: OnceLock<SymbolDeclarations>,
}

impl CandidateReads {
    /// The state of the publication that follows one holding `self` over `previous`.
    /// It shares the root directory while both graphs share their record root.
    pub(in crate::workspace) fn after(
        &self,
        previous: &NormalizedGraph,
        current: &NormalizedGraph,
    ) -> Arc<Self> {
        Arc::new(Self {
            root: if current.shares_record_root(previous) {
                Arc::clone(&self.root)
            } else {
                Arc::default()
            },
            ..Self::default()
        })
    }

    /// Declaration coverage of this publication, established by its first candidate read.
    pub(in crate::workspace) fn coverage(
        &self,
        establish: impl FnOnce() -> SymbolDeclarations,
    ) -> &SymbolDeclarations {
        self.coverage.get_or_init(establish)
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
        let root = self
            .root
            .get_or_init(|| Directory::of(graph.root_records()));
        let added = self
            .added
            .get_or_init(|| Directory::of(graph.added_records()));
        let segments = [(true, root), (false, added)];
        let language = address.language().name;
        for (held, directory) in segments {
            let failures = directory.failures.get(&language).into_iter().flatten();
            for (offset, error) in failures {
                if graph.record_position(held, *offset).is_some() {
                    return Err(error.clone());
                }
            }
        }
        let mut positions = segments
            .into_iter()
            .flat_map(|(held, directory)| {
                let offsets = directory.offsets.get(address).into_iter().flatten();
                offsets.filter_map(move |offset| graph.record_position(held, *offset))
            })
            .collect::<Vec<_>>();
        positions.sort_unstable();
        Ok(positions)
    }
}
