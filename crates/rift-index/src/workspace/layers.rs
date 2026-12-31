//! One index read layer by layer: its own graph, then the graph of the base it lies over.
//!
//! The graph of an overlay holds the files that differ from its base and nothing else. A
//! reader of normalized records takes them from [`WorkspaceIndex::graph_layers`], where
//! each graph comes with the files the index reads from it.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::{Contribution, ProjectPath, SourceUnitId};
use rift_error::{RiftError, errors};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::EdgeKind;
use rift_protocol::symbol_read::SymbolBinding;
use rift_provider::{NormalizedGraph, RankedMember};
use rift_syntax::{ByteRange, ShippedLanguage};

use super::{
    CANONICAL_EXAMPLES_MAX, IndexedFile, ReadableSymbol, ReadableSymbolMissing, WorkspaceIndex,
};
use crate::semantic::WorkspaceSemantics;

/// One graph of an index, and the files the index reads from it.
///
/// Record positions belong to [`Self::graph`] of the same layer.
#[derive(Clone, Copy, Debug)]
pub struct GraphLayer<'index> {
    index: &'index WorkspaceIndex,
    /// The paths a layer above answers for in place of this one.
    shadowed: Option<&'index BTreeSet<ProjectPath>>,
}

impl<'index> GraphLayer<'index> {
    /// The index that holds this layer's files.
    pub(super) const fn index(self) -> &'index WorkspaceIndex {
        self.index
    }

    /// The normalized graph of this layer's files. It can hold rows of files the layer does
    /// not answer for: [`Self::answers`] tells them apart.
    #[must_use]
    pub fn graph(self) -> &'index NormalizedGraph {
        self.index.semantics.graph()
    }

    /// Whether the index reads the rows of `unit` from this layer when the layer has any.
    #[must_use]
    pub fn answers(self, unit: &SourceUnitId) -> bool {
        self.shadowed.is_none_or(|shadowed| {
            unit.resolver().as_str() != "project" || !shadowed.contains(unit.key().as_str())
        })
    }

    /// Whether the index takes the parsed file at `path` from this layer.
    #[must_use]
    pub fn holds(self, path: &ProjectPath) -> bool {
        self.index.files.own().contains_key(path)
            && self
                .shadowed
                .is_none_or(|shadowed| !shadowed.contains(path))
    }

    /// Positions of the records the declarations of the file at `path` reach, none when
    /// another layer holds the file.
    #[must_use]
    pub fn file_records(self, path: &ProjectPath) -> Vec<usize> {
        let Some(file) = self
            .holds(path)
            .then(|| self.index.files.own().get(path))
            .flatten()
        else {
            return Vec::new();
        };
        let language = file.syntax().language().identity_segment();
        file.syntax()
            .symbols()
            .iter()
            .filter_map(|symbol| {
                self.index
                    .semantics
                    .record_position(&symbol.provider_address(&language, path.as_str()))
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Positions of the records the index reads from this layer: those with a member in a
    /// file the layer answers for, and those no file declares.
    pub fn records(self) -> impl Iterator<Item = usize> {
        (0..self.graph().record_count()).filter(move |&position| self.reads(position))
    }

    fn reads(self, position: usize) -> bool {
        if self.shadowed.is_none() {
            return true;
        }
        let mut declared = false;
        for source in self
            .graph()
            .record_contributions(position)
            .filter_map(Contribution::source)
        {
            if self.answers(source.unit()) {
                return true;
            }
            declared = true;
        }
        !declared
    }

    /// Whether a file this layer does not answer for declares a member of the record at
    /// `position`.
    pub(super) fn loses_members(self, position: usize) -> bool {
        self.shadowed.is_some()
            && self
                .graph()
                .record_contributions(position)
                .filter_map(Contribution::source)
                .any(|source| !self.answers(source.unit()))
    }

    /// Positions of the records of `identity` the index reads from this layer.
    fn records_of(self, identity: &SymbolAddress) -> impl Iterator<Item = usize> + use<'index> {
        self.index
            .candidate_reads
            .positions(self.graph(), identity)
            .into_iter()
            .filter(move |&position| self.reads(position))
    }

    /// The declarations of the record at `position` in the files this layer answers for.
    fn members(self, position: usize) -> Vec<&'index Contribution> {
        self.graph()
            .record_contributions(position)
            .filter(|member| {
                member
                    .source()
                    .is_none_or(|source| self.answers(source.unit()))
            })
            .collect()
    }

    /// What the record at `position` holds its identity under. Normalization makes one
    /// record of the declarations that share it.
    fn anchor(
        self,
        position: usize,
    ) -> Option<(&'index SymbolAddress, Option<&'index SymbolBinding>)> {
        self.graph()
            .record_contributions(position)
            .find_map(|member| Some((member.identity_anchor()?, member.candidate_binding())))
    }
}

/// One symbol record of the tree an index answers for: the records of its layers that
/// normalization would make one of, had one graph held every file.
#[derive(Debug)]
pub(super) struct TreeRecord<'index> {
    parts: Vec<(GraphLayer<'index>, usize)>,
}

impl<'index> TreeRecord<'index> {
    /// The index whose own record is this record: no other layer holds a part of it, and no
    /// member of it lies in a file the layer does not answer for.
    pub(super) fn alone(&self) -> Option<&'index WorkspaceIndex> {
        match self.parts[..] {
            [(layer, position)] if !layer.loses_members(position) => Some(layer.index),
            _ => None,
        }
    }
}

impl WorkspaceIndex {
    /// The graphs this index answers from: its own, then its base's less the files this
    /// index shadows. An index that holds every file has one layer, which answers for all.
    pub fn graph_layers(&self) -> impl Iterator<Item = GraphLayer<'_>> {
        let own = GraphLayer {
            index: self,
            shadowed: None,
        };
        let base = self.under().map(|(base, shadowed)| GraphLayer {
            index: base.index().as_ref(),
            shadowed: Some(shadowed.as_ref()),
        });
        std::iter::once(own).chain(base)
    }

    /// Whether this index and `other` read the parsed file at `path` from one index, itself or
    /// a base: its declarations and their addresses are then the same ones in both. An index
    /// that holds no such file shares none.
    #[must_use]
    pub fn shares_file(&self, other: &Self, path: &ProjectPath) -> bool {
        match (self.holder_of(path), other.holder_of(path)) {
            (Some(own), Some(others)) => std::ptr::eq(own, others),
            _ => false,
        }
    }

    /// The index that holds the parsed file this index reads at `path`: itself or its base.
    fn holder_of(&self, path: &ProjectPath) -> Option<&Self> {
        self.graph_layers()
            .find(|layer| layer.holds(path))
            .map(GraphLayer::index)
    }

    /// Whether a record this index reads, of its own files or of its base's, has the address
    /// `identity`. A file can lie in another layer than the one that declares its module.
    pub(super) fn declares(&self, identity: &SymbolAddress) -> bool {
        self.graph_layers()
            .any(|layer| layer.records_of(identity).next().is_some())
    }

    /// The records of `identity` in the tree this index answers for.
    pub(super) fn tree_records(&self, identity: &SymbolAddress) -> Vec<TreeRecord<'_>> {
        let mut records = Vec::<TreeRecord<'_>>::new();
        let mut anchored = BTreeMap::new();
        for layer in self.graph_layers() {
            for position in layer.records_of(identity) {
                let part = (layer, position);
                let joined = layer.anchor(position).and_then(|anchor| {
                    let next = records.len();
                    let record = *anchored.entry(anchor).or_insert(next);
                    (record < next).then_some(record)
                });
                match joined {
                    Some(record) => records[record].parts.push(part),
                    None => records.push(TreeRecord { parts: vec![part] }),
                }
            }
        }
        records
    }

    /// The declarations of `record` in the files each layer answers for, in the order the one
    /// record of a whole build holds them.
    pub(super) fn tree_members<'index>(
        &self,
        record: &TreeRecord<'index>,
    ) -> Vec<RankedMember<'index>> {
        let parts = record
            .parts
            .iter()
            .map(|&(layer, position)| (layer, layer.members(position)))
            .collect::<Vec<_>>();
        let several = parts.iter().map(|(_, held)| held.len()).sum::<usize>() > 1;
        let mut members = Vec::new();
        for (layer, held) in parts {
            // One declaration alone ranks before no other.
            let ranks = if several {
                self.definition_ranks(layer, &held)
            } else {
                vec![0; held.len()]
            };
            members.extend(
                ranks
                    .into_iter()
                    .zip(held)
                    .map(|(rank, contribution)| RankedMember {
                        rank,
                        graph: layer.graph(),
                        contribution,
                    }),
            );
        }
        members.sort_by(|left, right| left.contribution.key().cmp(right.contribution.key()));
        members
    }

    /// The readable object of `record`, assembled from the declarations each layer answers
    /// for as a whole build assembles its one record.
    pub(super) fn tree_object(
        &self,
        identity: &SymbolAddress,
        record: &TreeRecord<'_>,
    ) -> Result<ReadableSymbol, RiftError> {
        self.semantics
            .assembled_members(identity, self.tree_members(record))
            .and_then(ReadableSymbol::new)
            .ok_or_else(|| {
                errors::index::workspace_provider()
                    .source(ReadableSymbolMissing {
                        identity: identity.as_str().to_owned(),
                    })
                    .error()
            })
    }

    /// The [`NormalizedGraph::definition_ranks`] of `members`, declarations `layer` holds,
    /// where a file of either layer can define the type an implementation is for.
    pub(super) fn definition_ranks(
        &self,
        layer: GraphLayer<'_>,
        members: &[&Contribution],
    ) -> Vec<u8> {
        let graph = layer.graph();
        let implemented = graph
            .implemented_record(members)
            .and_then(|position| graph.record_state(position)?.1);
        let Some(implemented) = implemented.filter(|_| self.base().is_some()) else {
            return graph.definition_ranks(members);
        };
        let defining = self
            .graph_layers()
            .flat_map(|layer| {
                layer
                    .records_of(implemented)
                    .flat_map(move |position| layer.graph().defining_units(position))
                    .filter(move |unit| layer.answers(unit))
            })
            .collect();
        graph.definition_ranks_among(members, &defining)
    }

    /// Number of normalized symbol records this index answers, those of one graph over its
    /// whole tree.
    ///
    /// An overlay corrects its base's count: less the records the shadowed files alone
    /// declare, and less those that are one record with an own one. So the count reads the
    /// overlay's records and never walks the base's.
    #[must_use]
    pub fn symbol_count(&self) -> usize {
        let own = self.semantics.graph();
        let mut layers = self.graph_layers().skip(1);
        let (Some(beneath), Some((_, shadowed))) = (layers.next(), self.under()) else {
            return own.record_count();
        };
        let lost = shadowed
            .iter()
            .filter_map(|path| SourceUnitId::for_project(path).ok())
            .flat_map(|unit| beneath.graph().file_record_positions(&unit).to_vec())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|&position| !beneath.reads(position))
            .count();
        let joined = (0..own.record_count())
            .filter_map(|position| {
                let above = GraphLayer {
                    index: self,
                    shadowed: None,
                };
                let anchor = above.anchor(position)?;
                let identity = own.record_state(position)?.1?;
                beneath
                    .records_of(identity)
                    .find(|&position| beneath.anchor(position) == Some(anchor))
            })
            .count();
        let total = own.record_count() + beneath.graph().record_count();
        total.saturating_sub(lost).saturating_sub(joined)
    }

    /// The publication that resolved the static uses `unit` states: this overlay's
    /// resolution for a file it answers for in place of its base, else the base's.
    ///
    /// The resolution of an overlay reads every file and resolves the Rust uses of those
    /// files alone, so its counts for any other file say nothing.
    fn resolution_of(&self, unit: &SourceUnitId) -> &WorkspaceSemantics {
        match self.base() {
            Some(base) if !self.hides_base_uses(unit) => &base.index().semantics,
            _ => self.own_resolution(),
        }
    }

    fn own_resolution(&self) -> &WorkspaceSemantics {
        self.resolved_edges().unwrap_or(&self.semantics)
    }

    /// Sites the static pass left without a target, counted per edge kind.
    ///
    /// An overlay corrects its base's counts for the files it answers for, so the count
    /// never walks the base's files.
    #[must_use]
    pub fn static_targets_omitted(&self) -> BTreeMap<EdgeKind, u64> {
        let (Some(base), Some(invalidated)) = (self.base(), self.invalidated()) else {
            return self.semantics.static_targets_omitted().clone();
        };
        let below = &base.index().semantics;
        let mut omitted = below.static_targets_omitted().clone();
        for unit in invalidated
            .iter()
            .filter_map(|path| SourceUnitId::for_project(path).ok())
        {
            for (kind, count) in below.static_targets_omitted_in(&unit).into_iter().flatten() {
                if let Some(total) = omitted.get_mut(kind) {
                    *total = total.saturating_sub(*count);
                }
            }
            let own = self.own_resolution().static_targets_omitted_in(&unit);
            for (kind, count) in own.into_iter().flatten() {
                let total = omitted.entry(*kind).or_default();
                *total = total.saturating_add(*count);
            }
        }
        omitted.retain(|_, count| *count > 0);
        omitted
    }

    /// Each declaration this tree uses with the number of places that use it. A use of a
    /// package or runtime declaration counts nowhere.
    ///
    /// An overlay corrects its base's counts for the files it answers for, so a read never
    /// walks the uses of the other files.
    #[must_use]
    pub fn usage_counts(&self) -> BTreeMap<&SymbolAddress, u64> {
        let (Some(base), Some(invalidated)) = (self.base(), self.invalidated()) else {
            return self.semantics.usage_counts().collect();
        };
        let below = &base.index().semantics;
        let units = invalidated
            .iter()
            .filter_map(|path| SourceUnitId::for_project(path).ok())
            .collect::<Vec<_>>();
        let mut counts = below.usage_counts().collect::<BTreeMap<_, _>>();
        for (target, count) in units.iter().flat_map(|unit| below.usage_counts_in(unit)) {
            if let Some(total) = counts.get_mut(target) {
                *total = total.saturating_sub(count);
            }
        }
        let own = self.own_resolution();
        for (target, count) in units.iter().flat_map(|unit| own.usage_counts_in(unit)) {
            let total = counts.entry(target).or_default();
            *total = total.saturating_add(count);
        }
        counts.retain(|_, count| *count > 0);
        counts
    }

    /// Whether captured static calls cover the selected declaration or incoming language set.
    #[must_use]
    pub fn static_edge_calls_complete(&self, path: &ProjectPath, range: Option<ByteRange>) -> bool {
        if self.file(path).is_none() {
            return false;
        }
        match range {
            Some(range) => SourceUnitId::for_project(path)
                .is_ok_and(|unit| self.calls_complete_within(&unit, range)),
            None => self.static_call_evidence_complete(path),
        }
    }

    /// Whether static call evidence covers every file of the language of the file at `path`.
    ///
    /// An overlay corrects its base's count of files with an open call for the files it
    /// answers for, so the answer never walks the base's files.
    pub(crate) fn static_call_evidence_complete(&self, path: &ProjectPath) -> bool {
        let Ok(unit) = SourceUnitId::for_project(path) else {
            return false;
        };
        if !self.warnings.is_empty() {
            return false;
        }
        let (Some(base), Some(invalidated)) = (self.base(), self.invalidated()) else {
            return self.semantics.static_call_evidence_complete(&unit, None);
        };
        let Some((language, _)) = self.resolution_of(&unit).static_call_coverage(&unit) else {
            return false;
        };
        let below = &base.index().semantics;
        let mut gaps = below.static_call_gaps(language);
        for path in invalidated {
            let Ok(unit) = SourceUnitId::for_project(path) else {
                continue;
            };
            let open = match self.own_resolution().static_call_coverage(&unit) {
                Some((stated, complete)) => stated == language && !complete,
                None => self.file(path).and_then(call_language) == Some(language),
            };
            if open {
                return false;
            }
            if below.static_call_coverage(&unit) == Some((language, false)) {
                gaps = gaps.saturating_sub(1);
            }
        }
        gaps == 0
    }

    /// Whether static call evidence covers every call inside one contribution: no build
    /// warning, and no unresolved call site overlapping its byte range.
    pub(crate) fn static_call_evidence_complete_within(
        &self,
        (unit, start, end): &(SourceUnitId, u64, u64),
    ) -> bool {
        self.calls_complete_within(
            unit,
            ByteRange {
                start: *start,
                end: *end,
            },
        )
    }

    fn calls_complete_within(&self, unit: &SourceUnitId, range: ByteRange) -> bool {
        self.warnings.is_empty()
            && self
                .resolution_of(unit)
                .static_call_evidence_complete(unit, Some(range))
    }

    /// Resolved physical usages of one established target in this publication.
    pub fn static_usages(
        &self,
        target: &SymbolAddress,
    ) -> impl Iterator<
        Item = (
            &rift_core::DeclarationBinding,
            ByteRange,
            rift_core::FileKey,
            rift_core::ReferenceRole,
        ),
    > {
        self.static_usage_evidence(target)
            .map(|usage| (usage.binding, usage.range, usage.file_key, usage.role))
    }

    /// Resolved physical usages, including each exact target contribution the resolver
    /// selected, merged in the resolution order of a whole build.
    pub fn static_usage_evidence(
        &self,
        target: &SymbolAddress,
    ) -> impl Iterator<Item = rift_analysis::StaticUsage<'_>> {
        let resolved = self.resolved_edges().is_some();
        let own = self
            .own_resolution()
            .ordered_static_usage_evidence(target)
            .filter(move |(_, usage)| !resolved || self.hides_base_uses(usage.binding.unit()));
        let base = self
            .base()
            .into_iter()
            .flat_map(move |base| base.index().semantics.ordered_static_usage_evidence(target))
            .filter(move |(_, usage)| !self.hides_base_uses(usage.binding.unit()));
        super::overlay::Ascending::new(own, base).map(|(_, usage)| usage)
    }

    /// The first example identities of this tree in path order, each file's from the layer
    /// that holds it, as a whole build samples them.
    pub(super) fn layered_examples(&self) -> Vec<SymbolAddress> {
        let mut examples = Vec::<SymbolAddress>::new();
        for path in self.files.keys() {
            let Some(layer) = self.graph_layers().find(|layer| layer.holds(path)) else {
                continue;
            };
            for example in layer.index.documentation_declarations.examples(path) {
                if examples.len() < CANONICAL_EXAMPLES_MAX && !examples.contains(example) {
                    examples.push(example.clone());
                }
            }
            if examples.len() == CANONICAL_EXAMPLES_MAX {
                break;
            }
        }
        examples.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        examples
    }
}

/// The language whose files must all be resolved before a call into `file` is known to be
/// the last: JavaScript and TypeScript count as one, because their imports cross.
fn call_language(file: &IndexedFile) -> Option<ShippedLanguage> {
    WorkspaceSemantics::caller_language(file.syntax().language())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};

    use super::*;
    use crate::{SymbolMatch, WorkspaceBase, WorkspaceIndexLimits, WorkspaceIndexPreparation};

    /// One path of the overlay's tree with the text written there, or `None` for a deleted
    /// file.
    type Edit = (&'static str, Option<&'static str>);

    /// `src/caller.rs` calls what `src/callee.rs` declares and one name nothing declares.
    const MAIN: &[(&str, &str)] = &[
        ("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n"),
        (
            "src/lib.rs",
            "pub mod callee;\npub mod caller;\npub mod other;\n",
        ),
        ("src/callee.rs", "pub fn callee() {}\n"),
        (
            "src/caller.rs",
            "pub fn caller() {\n    crate::callee::callee();\n    absent();\n}\n",
        ),
        (
            "src/other.rs",
            "/// The other function.\npub fn other() {}\n",
        ),
        ("pkg/first.py", "def first():\n    return 1\n"),
        ("pkg/gone.py", "def gone():\n    return missing()\n"),
        ("pkg/moved.py", MOVED),
        ("pkg/second.py", "def second():\n    return 2\n"),
        ("pkg/third.py", "def third():\n    return 3\n"),
        ("pkg/fourth.py", "def fourth():\n    return 4\n"),
    ];

    const MOVED: &str = "def moved():\n    return missing()\n";

    const TREES: &[(&str, &[Edit])] = &[
        ("no own change", &[]),
        (
            "a changed file",
            &[(
                "src/other.rs",
                Some("pub fn other() {\n    crate::callee::callee();\n    absent();\n}\n"),
            )],
        ),
        ("a deleted file", &[("pkg/gone.py", None)]),
        (
            "a renamed file",
            &[("pkg/moved.py", None), ("pkg/renamed.py", Some(MOVED))],
        ),
    ];

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("fixture parent")).expect("directory");
        std::fs::write(path, text).expect("fixture file");
    }

    /// The main checkout of `files`, and the linked worktree `edits` makes of it with the
    /// folder that holds it. Every file is older than the Git index of its checkout, so Git
    /// proves each one no edit names to be the blob of the main checkout.
    fn checkouts(files: &[(&str, &str)], edits: &[Edit]) -> ([tempfile::TempDir; 2], PathBuf) {
        use rift_history::fixture::{commit_settled, git, init};

        let [main, parent] = [(); 2].map(|()| tempfile::tempdir().expect("root"));
        let linked = parent.path().join("linked");
        let paths = files.iter().map(|(path, _)| path);
        for (path, text) in files {
            write(main.path(), path, text);
        }
        init(main.path());
        commit_settled(main.path(), "main", paths.clone());
        git(
            main.path(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().expect("temporary path is UTF-8"),
                "HEAD",
            ],
        );
        let settled = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for path in paths {
            std::fs::File::options()
                .write(true)
                .open(linked.join(path))
                .and_then(|file| file.set_modified(settled))
                .expect("settled file");
        }
        git(&linked, &["update-index", "--refresh"]);
        for (path, text) in edits {
            match text {
                Some(text) => write(&linked, path, text),
                None => std::fs::remove_file(linked.join(path)).expect("deleted file"),
            }
        }
        ([main, parent], linked)
    }

    /// The tree `edits` makes of [`MAIN`], built over main's index and built whole.
    fn layered_and_whole(
        edits: &[Edit],
    ) -> (WorkspaceIndex, WorkspaceIndex, [tempfile::TempDir; 2]) {
        layered_and_whole_of(MAIN, edits)
    }

    /// The tree `edits` makes of `files`, built over the index of `files` and built whole.
    fn layered_and_whole_of(
        files: &[(&str, &str)],
        edits: &[Edit],
    ) -> (WorkspaceIndex, WorkspaceIndex, [tempfile::TempDir; 2]) {
        let (roots, linked) = checkouts(files, edits);
        let limits = WorkspaceIndexLimits::default();
        let inclusion = TextFileInclusion::default();
        let visibility = SourceVisibility::default();
        let whole = |root: &Path| {
            WorkspaceIndex::build(root, limits, &visibility, &inclusion).expect("whole build")
        };
        let mut preparation = WorkspaceIndexPreparation::new(
            &linked,
            limits,
            &inclusion,
            &LanguageFileSelections::default(),
        )
        .expect("preparation");
        let base = Arc::new(whole(roots[0].path()));
        assert!(preparation.overlay_on(WorkspaceBase::new(Some(7), base)));
        let total = preparation
            .discover(&visibility, &|| false)
            .expect("discovery");
        let index = preparation
            .advance_to(total, &|| false)
            .expect("overlay build");
        assert!(index.base().is_some(), "the build lies over main");
        assert_eq!(
            preparation.progress().symbols(),
            u64::try_from(index.symbol_count()).ok(),
            "progress counts the symbols of both layers"
        );
        let whole = whole(&linked);
        (index, whole, roots)
    }

    /// Every use of `name`'s declaration as its path and byte range.
    fn usages(index: &WorkspaceIndex, name: &str) -> Vec<(String, u64, u64)> {
        let matched: SymbolMatch<'_> = index.symbols(name).expect("matches")[0];
        let object = index.assembled_symbol(matched).expect("declaration");
        let target = object.identity().expect("established identity");
        let mut rows = index
            .static_usages(target)
            .map(|(binding, range, ..)| {
                (
                    binding.unit().key().as_str().to_owned(),
                    range.start,
                    range.end,
                )
            })
            .collect::<Vec<_>>();
        rows.sort();
        rows
    }

    #[test]
    fn static_evidence_of_an_overlay_covers_both_layers() {
        for (tree, edits) in TREES {
            let (index, whole, _roots) = layered_and_whole(edits);
            assert!(!usages(&whole, "callee").is_empty(), "{tree}");
            assert_eq!(usages(&index, "callee"), usages(&whole, "callee"), "{tree}");
            assert!(!whole.usage_counts().is_empty(), "{tree}");
            assert_eq!(index.usage_counts(), whole.usage_counts(), "{tree}");
            for (target, count) in index.usage_counts() {
                let places = index
                    .static_usages(target)
                    .map(|(binding, range, ..)| (binding.unit(), range))
                    .collect::<BTreeSet<_>>();
                assert_eq!(
                    count,
                    u64::try_from(places.len()).expect("count"),
                    "{target:?}"
                );
            }
            assert!(!whole.static_targets_omitted().is_empty(), "{tree}");
            assert_eq!(
                index.static_targets_omitted(),
                whole.static_targets_omitted(),
                "{tree}"
            );
            for file in whole.files() {
                let path = file.path();
                let every = ByteRange {
                    start: 0,
                    end: u64::try_from(file.source().len()).expect("length"),
                };
                for range in [None, Some(every)] {
                    assert_eq!(
                        index.static_edge_calls_complete(path, range),
                        whole.static_edge_calls_complete(path, range),
                        "{tree}: {} {range:?}",
                        path.as_str()
                    );
                }
            }
        }
    }

    /// Two Python files of main state a call without a target.
    #[test]
    fn incoming_calls_are_covered_once_no_file_of_the_language_has_an_open_call() {
        const CLOSED: &str = "def moved():\n    return 1\n";
        const OPEN: &str = "def second():\n    return missing()\n";
        let cases: [(&str, &[Edit], bool); 4] = [
            ("one of two deleted", &[("pkg/gone.py", None)], false),
            (
                "one deleted and one closed",
                &[("pkg/gone.py", None), ("pkg/moved.py", Some(CLOSED))],
                true,
            ),
            (
                "both deleted",
                &[("pkg/gone.py", None), ("pkg/moved.py", None)],
                true,
            ),
            (
                "both deleted and another opened",
                &[
                    ("pkg/gone.py", None),
                    ("pkg/moved.py", None),
                    ("pkg/second.py", Some(OPEN)),
                ],
                false,
            ),
        ];
        let path = ProjectPath::new("pkg/first.py").expect("path");
        for (tree, edits, covered) in cases {
            let (index, whole, _roots) = layered_and_whole(edits);
            for index in [&index, &whole] {
                assert_eq!(
                    index.static_edge_calls_complete(&path, None),
                    covered,
                    "{tree}"
                );
            }
        }
    }

    /// The files that call `late` are the same in both trees; only the file that declares it
    /// differs.
    #[test]
    fn an_unchanged_call_is_open_as_long_as_no_layer_declares_its_name() {
        const DECLARED: [(&str, &str, &str); 3] = [
            (
                "pkg/other.py",
                "def kept():\n    return 1\n",
                "def kept():\n    return 1\n\n\ndef late():\n    return 2\n",
            ),
            (
                "web/other.ts",
                "export function kept() { return 1; }\n",
                "export function kept() { return 1; }\nexport function late() { return 2; }\n",
            ),
            (
                "src/other.rs",
                "pub fn kept() {}\n",
                "pub fn kept() {}\npub fn late() {}\n",
            ),
        ];
        // A tree that answers for more than half of its files is built whole. The edits reach
        // no `alone` file, so the tree stays laid over main.
        const CALLERS: [(&str, &str); 14] = [
            ("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n"),
            ("src/lib.rs", "pub mod other;\npub mod user;\n"),
            (
                "src/user.rs",
                "use crate::other::{kept, late};\npub fn caller() {\n    kept();\n    late();\n}\n",
            ),
            ("pkg/__init__.py", ""),
            (
                "pkg/user.py",
                "from pkg.other import kept, late\n\n\ndef caller():\n    return kept() + late()\n",
            ),
            (
                "web/user.ts",
                "import { kept, late } from \"./other\";\nexport function caller() { return kept() + late(); }\n",
            ),
            ("pkg/alone0.py", "def alone0():\n    return 0\n"),
            ("pkg/alone1.py", "def alone1():\n    return 1\n"),
            ("pkg/alone2.py", "def alone2():\n    return 2\n"),
            ("pkg/alone3.py", "def alone3():\n    return 3\n"),
            ("pkg/alone4.py", "def alone4():\n    return 4\n"),
            ("pkg/alone5.py", "def alone5():\n    return 5\n"),
            ("pkg/alone6.py", "def alone6():\n    return 6\n"),
            ("pkg/alone7.py", "def alone7():\n    return 7\n"),
        ];
        for declared in [true, false] {
            let mut main = CALLERS.to_vec();
            let mut edits = Vec::<Edit>::new();
            for (path, without, with) in DECLARED {
                let (before, after) = if declared {
                    (without, with)
                } else {
                    (with, without)
                };
                main.push((path, before));
                edits.push((path, Some(after)));
            }
            let (index, whole, _roots) = layered_and_whole_of(&main, &edits);
            assert_eq!(usages(&index, "kept"), usages(&whole, "kept"));
            assert_eq!(index.usage_counts(), whole.usage_counts());
            assert_eq!(
                index.static_targets_omitted(),
                whole.static_targets_omitted()
            );
            for (path, ..) in DECLARED {
                let path = ProjectPath::new(path).expect("path");
                for index in [&index, &whole] {
                    assert_eq!(
                        index.static_edge_calls_complete(&path, None),
                        declared,
                        "{}",
                        path.as_str()
                    );
                }
            }
        }
    }

    #[test]
    fn a_file_another_module_line_places_reads_at_its_new_address() {
        let addresses = |index: &WorkspaceIndex| {
            let path = ProjectPath::new("src/other.rs").expect("path");
            let symbols = index.file(&path).expect("indexed file").syntax().symbols();
            (0..symbols.len())
                .map(|position| {
                    let address = index.symbol_fqdn_at(&path, position).expect("directory");
                    let object = address.as_ref().map(|address| {
                        let object = index.object_by_identity(address).expect("one object");
                        format!("{:?}", object.expect("the declared object").facts())
                    });
                    (address, object)
                })
                .collect::<Vec<_>>()
        };
        // Every block with the declaration it is attached to, and the warnings.
        let documentation = |index: &WorkspaceIndex| {
            let layer = index.documentation_layer().expect("documentation layer");
            let mut blocks = index
                .visible_documentation_blocks()
                .map(|block| (block.identity.0.clone(), block.symbol.clone()))
                .collect::<Vec<_>>();
            blocks.sort();
            let mut warnings = index
                .documentation_warnings()
                .map(|warning| format!("{warning:?}"))
                .collect::<Vec<_>>();
            warnings.sort();
            (layer.block_count(), layer.mapping_count(), blocks, warnings)
        };
        for (edit, lib) in [
            (
                "a renamed module",
                "pub mod callee;\npub mod caller;\n#[path = \"other.rs\"]\npub mod renamed;\n",
            ),
            (
                "a module in another",
                "pub mod callee;\npub mod caller;\npub mod inner {\n    #[path = \"../other.rs\"]\n    pub mod other;\n}\n",
            ),
            (
                "a file no module line names",
                "pub mod callee;\npub mod caller;\n",
            ),
        ] {
            let (index, whole, _roots) = layered_and_whole(&[("src/lib.rs", Some(lib))]);
            let base = index.base().expect("an overlay has a base").index();
            assert_ne!(
                addresses(base),
                addresses(&whole),
                "{edit} moves the unchanged file"
            );
            assert_eq!(addresses(&index), addresses(&whole), "{edit}");
            assert_ne!(
                documentation(base),
                documentation(&whole),
                "{edit} moves the comment of the unchanged file"
            );
            assert_eq!(documentation(&index), documentation(&whole), "{edit}");
        }
    }

    #[test]
    fn an_overlay_samples_the_examples_of_its_tree() {
        for (tree, edits) in TREES {
            let (index, whole, _roots) = layered_and_whole(edits);
            let examples = whole.canonical_examples(2).expect("whole sample");
            assert_eq!(examples.len(), 2, "{tree}");
            assert_eq!(
                index.canonical_examples(2).expect("layered sample"),
                examples,
                "{tree}"
            );
        }
    }

    #[test]
    fn the_layers_of_an_overlay_hold_the_records_of_its_tree() {
        let identities = |index: &WorkspaceIndex| {
            let mut identities = index
                .graph_layers()
                .flat_map(|layer| {
                    layer
                        .records()
                        .map(move |position| layer.graph().record_state(position))
                })
                .map(|state| state.and_then(|(_, identity)| identity.cloned()))
                .collect::<Vec<_>>();
            identities.sort();
            identities
        };
        for (tree, edits) in TREES {
            let (index, whole, _roots) = layered_and_whole(edits);
            assert_eq!(identities(&index), identities(&whole), "{tree}");
        }
    }

    /// `src/unit.ts` declares members of the module `src/shape.ts`, and with them the module.
    const AUGMENTED: &[(&str, &str)] = &[
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\", \"main\": \"src/index.ts\"}\n",
        ),
        (
            "src/index.ts",
            "export * from \"./shape\";\nexport { unit } from \"./unit\";\n",
        ),
        (
            "src/shape.ts",
            "export interface Rect {\n  side: number;\n}\nexport function made(): Rect {\n  return { side: 1 };\n}\nmade();\n",
        ),
        (
            "src/unit.ts",
            "import { type Rect } from \"./shape\";\nexport function unit(rect: Rect): number {\n  return rect.side;\n}\ndeclare module \"./shape\" {\n  interface Rect {\n    top: number;\n  }\n}\n",
        ),
        ("src/first.ts", "export function first(): void {}\n"),
        ("src/second.ts", "export function second(): void {}\n"),
        ("src/third.ts", "export function third(): void {}\n"),
    ];

    /// The only declaration of the module lies in the file the overlay answers for, so the
    /// module is a member once, as in a build of the tree that no longer declares it.
    #[test]
    fn a_module_only_a_replaced_file_declared_owns_its_uses_once() {
        let context = rift_protocol::context::LocalContext::capture(
            rift_protocol::identity::SourceAddress::parse(
                "rift://source?namespace=local&project=fixture&worktree=main&path=src/shape.ts",
            )
            .expect("source context"),
            rift_protocol::context::ResolverInputs::default(),
        )
        .expect("local context");
        // The count of the publications an index made is not a part of its tree.
        let encoded = |records: Vec<rift_protocol::occurrence::StoredOccurrence>| {
            let mut rows = records
                .into_iter()
                .map(|mut record| {
                    record.provider_revision = 0;
                    serde_json::to_string(&record).expect("record")
                })
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };
        let (index, whole, _roots) = layered_and_whole_of(
            AUGMENTED,
            &[(
                "src/unit.ts",
                Some(
                    "import { type Rect } from \"./shape\";\nexport function unit(rect: Rect): number {\n  return rect.side;\n}\n",
                ),
            )],
        );
        let base = index.base().expect("an overlay has a base").index();
        let records = whole.occurrence_records(&context).expect("records");
        let module = records
            .iter()
            .filter_map(|record| Some(&record.owner.as_ref()?.candidate.owner))
            .find(|owner| base.declares(owner) && !whole.declares(owner))
            .expect("a module that owns uses and that the replaced file alone declared")
            .clone();
        let owned = |index: &WorkspaceIndex| {
            let direction = rift_protocol::read::TraversalDirection::Out;
            let records =
                index.adjacent_records(&context, std::slice::from_ref(&module), direction);
            encoded(records.expect("records of the module"))
        };
        assert_eq!(owned(&index), owned(&whole));
        assert_eq!(
            encoded(index.occurrence_records(&context).expect("records")),
            encoded(records)
        );
    }
}
