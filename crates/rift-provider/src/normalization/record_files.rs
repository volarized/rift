//! Where a graph holds the records that each source file declares.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

use rift_core::SourceUnitId;

use super::{NormalizedGraph, admitted};

/// What tells the record positions of one file.
#[derive(Debug)]
pub(super) enum RecordFiles {
    /// The ordinals of the rows each file states, from the source blocks of the sole syntax
    /// provider. The graph has the record position of each row, so no record is read.
    Blocks(BTreeMap<SourceUnitId, Vec<Range<usize>>>),
    /// The positions themselves, read from every record.
    Records(BTreeMap<SourceUnitId, Vec<usize>>),
}

impl RecordFiles {
    pub(super) fn of(graph: &NormalizedGraph) -> Self {
        Self::from_blocks(graph).unwrap_or_else(|| Self::from_records(graph))
    }

    fn from_blocks(graph: &NormalizedGraph) -> Option<Self> {
        graph.ordinals.as_ref()?;
        let parts = admitted::sole_provider(graph.publications())?.source_parts()?;
        let mut files = BTreeMap::<_, Vec<_>>::new();
        for part in parts {
            let rows = part.start..part.start + part.rows.len();
            files.entry(part.unit.clone()).or_default().push(rows);
        }
        Some(Self::Blocks(files))
    }

    fn from_records(graph: &NormalizedGraph) -> Self {
        let mut files = BTreeMap::<SourceUnitId, Vec<usize>>::new();
        for (position, record) in graph.records().iter().enumerate() {
            for unit in graph.record_units(record) {
                match files.get_mut(unit) {
                    Some(rows) if rows.last() == Some(&position) => {}
                    Some(rows) => rows.push(position),
                    None => {
                        files.insert(unit.clone(), vec![position]);
                    }
                }
            }
        }
        Self::Records(files)
    }

    /// The positions in `graph`, which this was made of, of the records `unit` declares, in
    /// record order and each once.
    pub(super) fn positions(
        &self,
        graph: &NormalizedGraph,
        unit: &SourceUnitId,
    ) -> Cow<'_, [usize]> {
        match self {
            Self::Blocks(files) => {
                let rows = files.get(unit).into_iter().flatten().cloned().flatten();
                let mut positions = rows
                    .filter_map(|row| graph.syntax_record_position(row))
                    .collect::<Vec<_>>();
                positions.sort_unstable();
                positions.dedup();
                Cow::Owned(positions)
            }
            Self::Records(files) => Cow::Borrowed(files.get(unit).map_or(&[], Vec::as_slice)),
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        match self {
            Self::Blocks(files) => list_bytes(files),
            Self::Records(files) => list_bytes(files),
        }
    }
}

fn list_bytes<T>(files: &BTreeMap<SourceUnitId, Vec<T>>) -> usize {
    let nodes = rift_protocol::btree_material_bytes::<SourceUnitId, Vec<T>>(files.len());
    files.values().fold(nodes, |bytes, rows| {
        bytes.saturating_add(rows.capacity().saturating_mul(std::mem::size_of::<T>()))
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::{
        Contribution, ContributionKey, ContributionOrigin, DeclarationBinding, IndexRevision,
        ProviderId, ProviderRevision, ProviderSymbolId, SourceApplicability, SourceKind,
        SourceLocation, SourcePath, SourceRange, SourceResolverId, SourceRevision, SourceUnitId,
        TreeRevision,
    };
    use rift_protocol::identity::SymbolAddress;

    use super::super::records::RECORDS_READ;
    use super::RecordFiles;
    use crate::{NormalizedGraph, Normalizer, ProviderPublication, PublicationSet, SourceBlock};

    /// The declarations of one file: the name of each, and whether it is of the one symbol
    /// that several files declare.
    type File<'a> = (&'a str, &'a [(&'a str, bool)]);

    fn scope(revision: u64) -> (ProviderRevision, SourceRevision, TreeRevision) {
        (
            ProviderRevision::new(revision).expect("provider revision"),
            SourceRevision::new(revision).expect("source revision"),
            TreeRevision::new(revision).expect("tree revision"),
        )
    }

    fn unit(path: &str) -> SourceUnitId {
        SourceUnitId::new(
            SourceResolverId::new("project").expect("resolver"),
            SourcePath::new(path).expect("source path"),
        )
        .expect("source unit")
    }

    fn rows(revision: u64, &(path, names): &File<'_>) -> Vec<Contribution> {
        let (publication, source_revision, tree_revision) = scope(revision);
        let row = |(start, &(name, is_shared)): (u64, &(&str, bool))| {
            let row = Contribution::fact_builder(
                ContributionKey::new(
                    ProviderId::new("syntax").expect("provider"),
                    publication,
                    ProviderSymbolId::new(name).expect("provider symbol"),
                ),
                SourceApplicability::Exact {
                    source_revision,
                    tree_revision,
                },
                ContributionOrigin::new(
                    Some(SourceLocation::Project { package: None }),
                    SourceKind::Authored,
                )
                .expect("origin"),
            )
            .source(DeclarationBinding::new(
                unit(path),
                SourceRange::new(start, start + 1).expect("range"),
            ));
            let shared = "rift://symbol/rust/app#Shared";
            let row = if is_shared {
                row.identity_anchor(SymbolAddress::parse(shared).expect("identity"))
            } else {
                row
            };
            row.build().expect("row")
        };
        (0_u64..).zip(names).map(row).collect()
    }

    fn graph(
        revision: u64,
        publication: ProviderPublication,
        previous: Option<&NormalizedGraph>,
    ) -> NormalizedGraph {
        let (_, source_revision, tree_revision) = scope(revision);
        Normalizer::normalize(
            IndexRevision::new(revision).expect("index revision"),
            source_revision,
            tree_revision,
            &Arc::new(PublicationSet::empty().replaced(publication)),
            previous,
        )
        .expect("graph")
    }

    fn captured(
        revision: u64,
        files: &[File<'_>],
        previous: Option<&NormalizedGraph>,
    ) -> NormalizedGraph {
        let provider = ProviderId::new("syntax").expect("provider");
        let blocks = files.iter().map(|file| {
            let rows = rows(revision, file);
            SourceBlock::new(&provider, &unit(file.0), scope(revision), rows).expect("block")
        });
        let blocks = blocks.collect();
        let publication =
            ProviderPublication::from_source_blocks(provider, scope(revision), blocks, None);
        graph(revision, publication.expect("publication"), previous)
    }

    #[test]
    fn source_blocks_and_records_give_the_same_positions_after_every_edit() {
        let shared: &[_] = &[("b_shared", true), ("b", false)];
        let edits: [&[File<'_>]; 7] = [
            &[
                ("a.rs", &[("a_shared", true), ("a", false)]),
                ("b.rs", shared),
                ("c.rs", &[("c", false)]),
            ],
            // `a.rs` grew.
            &[
                (
                    "a.rs",
                    &[("a_new", false), ("a_shared", true), ("a", false)],
                ),
                ("b.rs", shared),
                ("c.rs", &[("c", false)]),
            ],
            // `a.rs` shrank.
            &[
                ("a.rs", &[("a_shared", true)]),
                ("b.rs", shared),
                ("c.rs", &[("c", false)]),
            ],
            // `a.rs` leaves the shared symbol to `b.rs`, and `c.rs` keeps its row.
            &[
                ("a.rs", &[("a", false)]),
                ("b.rs", shared),
                ("c.rs", &[("c", false)]),
            ],
            // `c.rs` is empty.
            &[("a.rs", &[("a", false)]), ("b.rs", shared), ("c.rs", &[])],
            // `c.rs` is gone.
            &[("a.rs", &[("a", false)]), ("b.rs", shared)],
            // `a.rs` is `d.rs` now.
            &[("b.rs", shared), ("d.rs", &[("d_shared", true)])],
        ];
        let mut previous = None;
        for (revision, files) in (1_u64..).zip(edits) {
            let edited = captured(revision, files, previous.as_ref());
            let cold = captured(revision, files, None);
            for graph in [&edited, &cold] {
                let blocks = RecordFiles::from_blocks(graph).expect("source blocks");
                let records = RecordFiles::from_records(graph);
                for path in ["a.rs", "b.rs", "c.rs", "d.rs", "never.rs"] {
                    let unit = unit(path);
                    let positions = graph.file_record_positions(&unit);
                    assert_eq!(
                        positions,
                        records.positions(graph, &unit),
                        "{path} at {revision}"
                    );
                    assert_eq!(positions, blocks.positions(graph, &unit));
                    let stated = files.iter().find(|(stated, _)| *stated == path);
                    let stated = stated.map_or(0, |(_, names)| names.len());
                    assert_eq!(positions.len(), stated, "{path} at {revision}");
                }
            }
            previous = Some(edited);
        }
    }

    #[test]
    fn the_positions_of_one_file_read_no_record() {
        let names = (0..64)
            .map(|file| (format!("{file:02}.rs"), format!("name_{file:02}")))
            .collect::<Vec<_>>();
        let declared = names
            .iter()
            .map(|(_, name)| [(name.as_str(), false)])
            .collect::<Vec<_>>();
        let mut files = names
            .iter()
            .zip(&declared)
            .map(|((path, _), names)| (path.as_str(), names.as_slice()))
            .collect::<Vec<_>>();
        let first = captured(1, &files, None);
        let edited = [("name_07", false), ("new", false)];
        files[7].1 = &edited;
        let next = captured(2, &files, Some(&first));
        assert!(next.records.borrowed_layout());

        let before = RECORDS_READ.get();
        assert_eq!(next.file_record_positions(&unit("07.rs")).len(), 2);
        assert_eq!(next.file_record_positions(&unit("08.rs")).len(), 1);
        assert_eq!(RECORDS_READ.get(), before);
        assert!(next.records.borrowed_layout());
    }

    #[test]
    fn rows_outside_source_blocks_have_the_positions_their_records_state() {
        let files: [File<'_>; 2] = [
            ("a.rs", &[("a_shared", true), ("a", false)]),
            ("b.rs", &[("b_shared", true)]),
        ];
        let rows = files.iter().flat_map(|file| rows(1, file)).collect();
        let publication = ProviderPublication::new(
            ProviderId::new("syntax").expect("provider"),
            scope(1).0,
            rows,
        );
        let graph = graph(1, publication.expect("publication"), None);
        assert!(RecordFiles::from_blocks(&graph).is_none());
        let first = graph.file_record_positions(&unit("a.rs"));
        let second = graph.file_record_positions(&unit("b.rs"));
        assert_eq!((first.len(), second.len()), (2, 1));
        assert!(first.contains(&second[0]));
    }
}
