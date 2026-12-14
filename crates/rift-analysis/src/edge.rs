//! Bidirectional symbol reference adjacency, derived once from one [`NormalizedGraph`].
//!
//! [`EdgeStore::build`] walks [`NormalizedGraph::references`] once and emits one
//! [`Edge`] per reference target a provider resolved to an established symbol
//! (`NormalizedTarget::Symbol`); a target the graph could not resolve
//! (`NormalizedTarget::Contribution`) contributes no edge. `NormalizedGraph::references`
//! carries resolution. Syntax headers retain syntax derivation, and normalized edges
//! retain the derivation their provider supplied.
//!
//! An edge's `from` is the enclosing definition: the definition record whose contribution
//! range is the smallest range containing the reference occurrence in the same source unit.
//! One [`EnclosingDefinitions`] per unit holds those ranges, built once from every
//! `Contribution::source` binding a record's contributions carry, and resolves each
//! occurrence against it. A reference outside every declaration uses the source module's
//! canonical identity, derived from the shared namespace of the unit's declarations.
//!
//! An edge's `kind` is [`role_kind`]'s mapping of the reference's [`ReferenceRole`].
//!
//! An edge's `occurrence` is the reference's own [`DeclarationBinding`]: unit and byte range.
//!
//! Building stops at [`EDGES_MAX`] edges and [`EdgeStore::dropped_edges`] counts the rest. Static
//! resolution ends on its work budgets. [`EdgeStore::is_complete`] reports both.

use rift_syntax::ShippedLanguage;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use rift_core::{DeclarationBinding, LoopBudget, ReferenceRole, SourceUnitId};
use rift_protocol::identity::{SymbolAddress, SymbolPath};
use rift_protocol::read::EdgeKind;
use rift_provider::{NormalizedGraph, NormalizedReference, NormalizedTarget};

use crate::EnclosingDefinitions;
#[cfg(test)]
use crate::static_resolution::StaticOccurrence;
use crate::static_resolution::{ExternalOccurrence, OccurrenceRange, StaticResolution};

/// Most edges one [`EdgeStore`] holds across both directions combined.
///
/// The publication set a build normalizes is already bounded by
/// [`PublicationLimits`](rift_provider::PublicationLimits), so this cap sits above what any
/// accepted publication can carry. It bounds the store's own construction work and memory
/// against a graph built outside those limits.
pub const EDGES_MAX: usize = 10_000_000;

mod incremental;
type Adjacency = Arc<BTreeMap<SymbolAddress, Arc<Vec<Edge>>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileModuleReference {
    None,
    Binding,
    Specifier,
    CommonJsExportImport,
    IncompleteLocalExport,
    ImportedExportSelector,
    InlineImportType,
    CommonJsArgumentImport,
    InlineImportModule,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TargetEvidence {
    owner: Option<rift_protocol::identity::SymbolNamespace>,
    contribution: Option<DeclarationBinding>,
    revision: Option<Arc<rift_protocol::revision::Revision>>,
}

impl TargetEvidence {
    fn new(
        contribution: Option<&DeclarationBinding>,
        revision: Option<&rift_protocol::revision::Revision>,
        owner: Option<&rift_protocol::identity::SymbolNamespace>,
    ) -> Option<Arc<Self>> {
        (contribution.is_some() || revision.is_some() || owner.is_some()).then(|| {
            Arc::new(Self {
                owner: owner.cloned(),
                contribution: contribution.cloned(),
                revision: revision.cloned().map(Arc::new),
            })
        })
    }
}

/// One resolved reference edge: the enclosing definition a reference occurred in, the
/// established symbol it resolved to, and the reference's portable category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    from: SymbolAddress,
    to: SymbolAddress,
    kind: EdgeKind,
    occurrence: DeclarationBinding,
    target: Option<Arc<TargetEvidence>>,
    static_callee: Option<rift_syntax::ByteRange>,
    derivation: rift_protocol::read::EdgeDerivation,
    from_graph: bool,
    file_module_reference: FileModuleReference,
}

impl Edge {
    /// Whether the normalized graph already carries this edge.
    pub(crate) const fn is_graph_edge(&self) -> bool {
        self.from_graph
    }

    /// Whether this reference waits for checked ECMAScript package projection.
    pub(crate) const fn is_file_module_reference(&self) -> bool {
        !matches!(self.file_module_reference, FileModuleReference::None)
    }

    /// A checked import at the written module specifier.
    pub(crate) const fn is_written_module_specifier(&self) -> bool {
        matches!(self.file_module_reference, FileModuleReference::Specifier)
    }

    pub(crate) const fn is_deferred_commonjs_export_import(&self) -> bool {
        matches!(
            self.file_module_reference,
            FileModuleReference::CommonJsExportImport
        )
    }

    /// A local selector checked independently in an incomplete declaration file.
    pub(crate) const fn is_incomplete_local_export_reference(&self) -> bool {
        matches!(
            self.file_module_reference,
            FileModuleReference::IncompleteLocalExport
        )
    }

    /// A reference at a checked export selector naming an imported declaration.
    pub(crate) const fn is_imported_export_selector(&self) -> bool {
        matches!(
            self.file_module_reference,
            FileModuleReference::ImportedExportSelector
        )
    }

    /// A written qualifier in a checked relative inline TypeScript import type.
    pub(crate) const fn is_inline_import_type_reference(&self) -> bool {
        matches!(
            self.file_module_reference,
            FileModuleReference::InlineImportType
        )
    }

    /// The module specifier in a checked relative inline TypeScript import type.
    pub(crate) const fn is_inline_import_module(&self) -> bool {
        matches!(
            self.file_module_reference,
            FileModuleReference::InlineImportModule
        )
    }

    /// A checked literal load used as a direct call argument.
    pub(crate) const fn is_commonjs_argument_import(&self) -> bool {
        matches!(
            self.file_module_reference,
            FileModuleReference::CommonJsArgumentImport
        )
    }

    /// Projects this resolved reference with its physical occurrence.
    #[must_use]
    pub fn to_protocol(&self) -> rift_protocol::index::StoredEdge {
        rift_protocol::index::StoredEdge {
            producer: None,
            from: self.from.clone(),
            to: self.to.clone(),
            kind: rift_protocol::read::ExactKind(self.kind.as_ref().to_owned()),
            kinds: vec![self.kind],
            occurrence: Some((&self.occurrence).into()),
            target_source: self.target_source().map(Into::into),
            target_revision: self.target_revision().cloned(),
            provider: rift_protocol::read::EdgeProvider::Static,
            derivation: self.derivation,
            confidence: None,
            extensions: rift_protocol::read::Extensions::default(),
        }
    }
    /// The enclosing definition the edge starts at.
    #[must_use]
    pub const fn from(&self) -> &SymbolAddress {
        &self.from
    }

    /// The established symbol the edge points at.
    #[must_use]
    pub const fn to(&self) -> &SymbolAddress {
        &self.to
    }

    /// The edge's portable category, derived from the reference's role.
    #[must_use]
    pub const fn kind(&self) -> EdgeKind {
        self.kind
    }

    /// Where the reference occurred: source unit and byte range.
    #[must_use]
    pub const fn occurrence(&self) -> &DeclarationBinding {
        &self.occurrence
    }

    /// The physical contribution established by resolution.
    #[must_use]
    pub fn target_source(&self) -> Option<&DeclarationBinding> {
        self.target
            .as_ref()
            .and_then(|target| target.contribution.as_ref())
    }

    /// The selected owner established by resolution or its physical source.
    #[must_use]
    pub fn target_owner(&self) -> Option<rift_protocol::identity::SymbolAddressNamespace> {
        self.target_source()
            .and_then(|binding| binding.unit().source_owner())
            .cloned()
            .or_else(|| {
                self.target
                    .as_ref()?
                    .owner
                    .as_ref()
                    .map(rift_protocol::identity::SymbolNamespace::address_namespace)
            })
    }

    /// The package or runtime release selected for the target.
    #[must_use]
    pub fn target_revision(&self) -> Option<&rift_protocol::revision::Revision> {
        self.target
            .as_ref()
            .and_then(|target| target.revision.as_deref())
    }

    /// The authored static callee range used to compare independently resolved call sites.
    #[must_use]
    pub const fn static_callee(&self) -> Option<rift_syntax::ByteRange> {
        self.static_callee
    }
}

/// Each unit's definition ranges, resolving which definition encloses one reference
/// occurrence.
///
/// Built once from every contribution [`NormalizedGraph::records`] holds that carries a
/// `Contribution::source` binding - only a definition's own declaring contribution sets
/// that binding, so this is exactly the set of definitions with a placeable range.
/// Complexity is proportional to the graph's own record and contribution count, both
/// already bounded by [`PublicationLimits`](rift_provider::PublicationLimits).
#[derive(Debug)]
pub(crate) struct UnitDefinitions {
    publication: std::sync::Weak<rift_provider::PublicationSet>,
    spans: DefinitionSpans,
    edge_modules: BTreeMap<SourceUnitId, SymbolAddress>,
    adjacency: Option<Arc<incremental::Snapshot>>,
}

#[derive(Debug)]
struct DefinitionSpans(BTreeMap<SourceUnitId, Arc<EnclosingDefinitions<SymbolAddress>>>);

/// Admitted syntax rows for each physical unit and the previous checked definition spans.
#[derive(Debug, Default)]
pub(crate) struct DefinitionReuse {
    pub(crate) previous: Option<Arc<UnitDefinitions>>,
    pub(crate) current: BTreeMap<SourceUnitId, (Range<usize>, bool)>,
}

#[cfg(test)]
thread_local! {
    static DEFINITION_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl UnitDefinitions {
    fn build(graph: &NormalizedGraph) -> Self {
        #[cfg(test)]
        DEFINITION_BUILDS.set(DEFINITION_BUILDS.get() + 1);
        Self::collect(graph, 0..graph.record_count(), None)
    }

    fn collect(
        graph: &NormalizedGraph,
        positions: impl IntoIterator<Item = usize>,
        units: Option<&BTreeSet<SourceUnitId>>,
    ) -> Self {
        let mut by_unit: BTreeMap<SourceUnitId, Vec<(u64, u64, SymbolAddress)>> = BTreeMap::new();
        let mut namespaces = BTreeMap::<SourceUnitId, (SymbolAddress, usize)>::new();
        let mut declared_edge_modules = BTreeMap::<SourceUnitId, SymbolAddress>::new();
        let rust = ShippedLanguage::Rust.language();
        // A Rust source module shares its record with the `mod` item of its parent file,
        // so only its own whole-file contribution is classified as the module.
        let rust_source_module = |facts: &rift_core::PortableSymbolFacts| {
            facts.language() == &rust
                && rift_syntax::RustSymbolKind::Module.matches(&facts.kind().0)
                && rift_syntax::RustSourceModule::parse(facts.qualified_name()).is_some()
        };
        for position in positions {
            let Some((_, Some(identity))) = graph.record_state(position) else {
                continue;
            };
            // The module classification and parent identity belong to the entire record.
            let contributions = graph.record_member_facts(position);
            let mut declared = None;
            for (binding, facts) in contributions
                .clone()
                .filter_map(|(binding, facts)| Some((binding?, facts)))
                .filter(|(binding, _)| units.is_none_or(|units| units.contains(binding.unit())))
            {
                let range = binding.range();
                let python_module = *declared.get_or_insert_with(|| {
                    contributions
                        .clone()
                        .filter_map(|(_, facts)| facts)
                        .any(|facts| {
                            ShippedLanguage::of(facts.language()) == Some(ShippedLanguage::Python)
                                && facts.kind().0 == "module"
                        })
                });
                if python_module || facts.is_some_and(rust_source_module) {
                    // The module owns occurrences outside its declarations. An exact
                    // declaration keeps its owner when its range covers the whole unit,
                    // such as a Rust function written as the whole source file.
                    declared_edge_modules.insert(binding.unit().clone(), identity.clone());
                    continue;
                }
                namespaces
                    .entry(binding.unit().clone())
                    .and_modify(|(first, shared)| {
                        *shared = shared_namespace_len(first, identity, *shared);
                    })
                    .or_insert_with(|| (identity.clone(), identity.path().module().len()));
                by_unit.entry(binding.unit().clone()).or_default().push((
                    range.start(),
                    range.end(),
                    identity.clone(),
                ));
            }
        }
        let by_unit = by_unit
            .into_iter()
            .map(|(unit, spans)| (unit, Arc::new(EnclosingDefinitions::new(spans))))
            .collect();
        let mut edge_modules = namespaces
            .into_iter()
            .filter_map(|(unit, (address, shared))| {
                if shared == 0 {
                    return None;
                }
                let path = address.path();
                let namespace = if shared == path.module().len() {
                    path.with_declarations(Vec::new())
                } else {
                    SymbolPath::from_module(path.module()[..shared].to_vec())
                };
                let module = address.with_path(&namespace).ok()?;
                Some((unit, module))
            })
            .collect::<BTreeMap<_, _>>();
        edge_modules.extend(declared_edge_modules);
        Self {
            publication: Arc::downgrade(graph.publications()),
            adjacency: None,
            spans: DefinitionSpans(by_unit),
            edge_modules,
        }
    }

    fn reuse(graph: &NormalizedGraph, input: &DefinitionReuse) -> Option<Self> {
        let previous = input.previous.as_ref()?;
        let mut dirty = graph.carried_units_from(&previous.publication)?.clone();
        for (unit, (rows, carried)) in &input.current {
            if *carried {
                continue;
            }
            dirty.insert(unit.clone());
            for ordinal in rows.clone() {
                let record = graph.syntax_record_position(ordinal)?;
                // A changed contribution can alter the module classification of the
                // whole record, including its other physical declarations.
                for (source, _) in graph.record_member_facts(record) {
                    dirty.insert(source?.unit().clone());
                }
            }
        }
        if dirty.len() > 128 && dirty.len() > input.current.len() / 4 {
            return None;
        }
        let mut positions = BTreeSet::new();
        for unit in &dirty {
            // A removed unit has no spans in this publication.
            let Some((rows, _)) = input.current.get(unit) else {
                continue;
            };
            for ordinal in rows.clone() {
                positions.insert(graph.syntax_record_position(ordinal)?);
            }
        }
        let mut current = Self::collect(graph, positions, Some(&dirty));
        let carries =
            |unit: &SourceUnitId| input.current.contains_key(unit) && !dirty.contains(unit);
        current.spans.0.extend(
            previous
                .spans
                .0
                .iter()
                .filter(|(unit, _)| carries(unit))
                .map(|(unit, spans)| (unit.clone(), Arc::clone(spans))),
        );
        current.edge_modules.extend(
            previous
                .edge_modules
                .iter()
                .filter(|(unit, _)| carries(unit))
                .map(|(unit, module)| (unit.clone(), module.clone())),
        );
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.edge_definitions",
            dirty_units = dirty.len(),
            units = input.current.len(),
            "Reused captured definition ranges"
        );
        Some(current)
    }

    pub(crate) fn retained_heap<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let mut tracker = tracker;
        let publication = if self.publication.strong_count() == 0
            && tracker.track(self.publication.as_ptr().cast::<()>())
        {
            std::mem::size_of::<rift_provider::PublicationSet>() + 2 * std::mem::size_of::<usize>()
        } else {
            0
        };
        let (spans, tracker) = self.spans.0.get_heap_size_with_tracker(tracker);
        let (modules, tracker) = self.edge_modules.get_heap_size_with_tracker(tracker);
        let (adjacency, tracker) = match &self.adjacency {
            Some(adjacency) => rift_protocol::retained_arc_material(
                adjacency,
                tracker,
                incremental::Snapshot::retained,
            ),
            None => (0, tracker),
        };
        (
            publication
                .saturating_add(spans)
                .saturating_add(modules)
                .saturating_add(adjacency),
            tracker,
        )
    }

    #[cfg(test)]
    pub(crate) fn shares_spans(&self, other: &Self, unit: &SourceUnitId) -> bool {
        self.spans
            .0
            .get(unit)
            .zip(other.spans.0.get(unit))
            .is_some_and(|(left, right)| Arc::ptr_eq(left, right))
    }
}

impl DefinitionSpans {
    /// The innermost definition enclosing the occurrence, then its unit's module.
    fn resolve<'definitions>(
        &'definitions self,
        edge_modules: &'definitions BTreeMap<SourceUnitId, SymbolAddress>,
        occurrence: &DeclarationBinding,
    ) -> Option<&'definitions SymbolAddress> {
        let range = occurrence.range();
        self.0
            .get(occurrence.unit())
            .and_then(|definitions| definitions.resolve(range.start(), range.end()))
            .or_else(|| edge_modules.get(occurrence.unit()))
    }
}

#[derive(Default)]
struct DefinitionCursor<'a> {
    unit: Option<&'a SourceUnitId>,
    definitions: Option<&'a EnclosingDefinitions<SymbolAddress>>,
    module: Option<&'a SymbolAddress>,
}

impl<'a> DefinitionCursor<'a> {
    fn resolve(
        &mut self,
        spans: &'a DefinitionSpans,
        modules: &'a BTreeMap<SourceUnitId, SymbolAddress>,
        occurrence: &'a DeclarationBinding,
    ) -> Option<&'a SymbolAddress> {
        let unit = occurrence.unit();
        if self.unit != Some(unit) {
            self.unit = Some(unit);
            self.definitions = spans.0.get(unit).map(Arc::as_ref);
            self.module = modules.get(unit);
        }
        let range = occurrence.range();
        self.definitions
            .and_then(|definitions| definitions.resolve(range.start(), range.end()))
            .or(self.module)
    }
}

/// Number of leading namespace components the unit's declarations share.
fn shared_namespace_len(first: &SymbolAddress, next: &SymbolAddress, limit: usize) -> usize {
    if first.language() != next.language() {
        return 0;
    }
    let first = first.path();
    let next = next.path();
    if first.is_file() || next.is_file() {
        // A shared directory cannot identify a source file.
        return if first.is_file() == next.is_file() && first.module() == next.module() {
            limit
        } else {
            0
        };
    }
    first.module()[..limit]
        .iter()
        .zip(next.module())
        .take_while(|(left, right)| left == right)
        .count()
}

/// Maps one reference's portable [`ReferenceRole`] onto the wire [`EdgeKind`] this
/// store's edges carry. `Unknown` - a provider exposing no sharper role - and every role this
/// mapping has no sharper kind for falls back to `References`, the kind's general-mention
/// sense.
pub(crate) const fn role_kind(role: ReferenceRole) -> EdgeKind {
    match role {
        ReferenceRole::Definition => EdgeKind::Declares,
        ReferenceRole::Read => EdgeKind::Reads,
        ReferenceRole::Write => EdgeKind::Writes,
        ReferenceRole::Import => EdgeKind::Imports,
        ReferenceRole::Call => EdgeKind::Calls,
        ReferenceRole::Type => EdgeKind::HasType,
        ReferenceRole::Unknown => EdgeKind::References,
    }
}

/// The edges one reference contributes: one per [`NormalizedTarget::Symbol`] target. A
/// [`NormalizedTarget::Contribution`] target - the graph never resolved it to an established
/// symbol - contributes no edge.
fn reference_edges<'graph>(
    reference: &'graph NormalizedReference,
    from: &'graph SymbolAddress,
    kind: EdgeKind,
) -> impl Iterator<Item = Edge> + 'graph {
    reference.targets().iter().filter_map(move |target| {
        let NormalizedTarget::Symbol(to) = target else {
            return None;
        };
        Some(Edge {
            from: from.clone(),
            to: to.clone(),
            kind,
            occurrence: reference.binding().clone(),
            target: None,
            static_callee: None,
            derivation: rift_protocol::read::EdgeDerivation::Resolution,
            from_graph: false,
            file_module_reference: FileModuleReference::None,
        })
    })
}

/// Orders two edges sharing one adjacency-list key by their other endpoint, then kind, then
/// occurrence position - so an outgoing list (constant `from`) orders by `to` and an
/// incoming list (constant `to`) orders by `from`, and two edges to the same neighbor from
/// different call sites still land in a stable order.
fn edge_order(left: &Edge, right: &Edge) -> Ordering {
    (
        &left.from,
        &left.to,
        left.kind,
        left.occurrence.unit(),
        left.occurrence.range().start(),
        left.occurrence.range().end(),
        left.target_revision(),
        left.target
            .as_ref()
            .and_then(|target| target.owner.as_ref()),
    )
        .cmp(&(
            &right.from,
            &right.to,
            right.kind,
            right.occurrence.unit(),
            right.occurrence.range().start(),
            right.occurrence.range().end(),
            right.target_revision(),
            right
                .target
                .as_ref()
                .and_then(|target| target.owner.as_ref()),
        ))
}

/// Bidirectional symbol reference adjacency for one normalized graph.
///
/// See the module doc for what an edge carries and how `from`, `kind`, and truncation are
/// derived.
#[derive(Debug, PartialEq, Eq)]
pub struct EdgeStore {
    outgoing: Adjacency,
    incoming: Adjacency,
    dropped_edges: u64,
    /// Whether static resolution ended on a work budget before it read every site.
    resolution_ended: bool,
    edge_modules: BTreeMap<SourceUnitId, SymbolAddress>,
}

impl get_size2::GetSize for Edge {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(
        &self,
        mut tracker: T,
    ) -> (usize, T) {
        let mut bytes: usize = 0;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.from, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.to, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.occurrence, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        if let Some(target) = &self.target {
            let (field, next) =
                rift_protocol::retained_arc_material(target, tracker, |target, tracker| {
                    let (contribution, tracker) = get_size2::GetSize::get_heap_size_with_tracker(
                        &target.contribution,
                        tracker,
                    );
                    let (revision, tracker) = if let Some(revision) = &target.revision {
                        rift_protocol::retained_arc_material(
                            revision,
                            tracker,
                            get_size2::GetSize::get_heap_size_with_tracker,
                        )
                    } else {
                        (0, tracker)
                    };
                    let (owner, tracker) =
                        get_size2::GetSize::get_heap_size_with_tracker(&target.owner, tracker);
                    (
                        contribution.saturating_add(revision).saturating_add(owner),
                        tracker,
                    )
                });
            bytes = bytes.saturating_add(field);
            tracker = next;
        }
        (bytes, tracker)
    }
}

impl get_size2::GetSize for EdgeStore {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (outgoing, tracker) = incremental::retained_adjacency(&self.outgoing, tracker);
        let (incoming, tracker) = incremental::retained_adjacency(&self.incoming, tracker);
        let (modules, tracker) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.edge_modules, tracker);
        (
            outgoing.saturating_add(incoming).saturating_add(modules),
            tracker,
        )
    }
}

/// Edges of static occurrences whose targets a dependency or standard library owns.
fn admit_external<'a>(
    external: &'a [ExternalOccurrence],
    spans: &'a DefinitionSpans,
    edge_modules: &'a BTreeMap<SourceUnitId, SymbolAddress>,
    admitted: &mut BTreeMap<&'a SymbolAddress, Vec<Edge>>,
) {
    let mut definitions = DefinitionCursor::default();
    for occurrence in external {
        if let Some(row) =
            incremental::View::external(occurrence, &mut definitions, spans, edge_modules)
        {
            admitted.entry(row.from).or_default().push(row.owned());
        }
    }
}

fn admit_occurrences<'a>(
    occurrences: OccurrenceRange<'a>,
    spans: &'a DefinitionSpans,
    edge_modules: &'a BTreeMap<SourceUnitId, SymbolAddress>,
    admitted: &mut BTreeMap<&'a SymbolAddress, Vec<Edge>>,
    file_module_reference: FileModuleReference,
) {
    let mut definitions = DefinitionCursor::default();
    for occurrence in occurrences.iter() {
        if let Some(row) = incremental::View::occurrence(
            occurrence,
            &mut definitions,
            spans,
            edge_modules,
            file_module_reference,
        ) {
            admitted.entry(row.from).or_default().push(row.owned());
        }
    }
}

fn collect_occurrence_edges<'a>(
    occurrences: OccurrenceRange<'a>,
    spans: &'a DefinitionSpans,
    edge_modules: &'a BTreeMap<SourceUnitId, SymbolAddress>,
    file_module_reference: FileModuleReference,
) -> BTreeMap<&'a SymbolAddress, Vec<Edge>> {
    let collect = |rows: OccurrenceRange<'a>| {
        let mut edges = BTreeMap::new();
        admit_occurrences(rows, spans, edge_modules, &mut edges, file_module_reference);
        edges
    };
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::{IntoParallelIterator, ParallelIterator};
        const CHUNK_ROWS: usize = 24_576;
        let count = occurrences.len();
        if count > CHUNK_ROWS {
            let mut chunks = (0..count.div_ceil(CHUNK_ROWS))
                .into_par_iter()
                .map(|chunk| {
                    let first = chunk * CHUNK_ROWS;
                    collect(occurrences.subrange(first..(first + CHUNK_ROWS).min(count)))
                })
                .collect::<Vec<_>>();
            let first = std::mem::take(&mut chunks[0]);
            // Edges equal under edge_order retain their original order inside an
            // admission batch, including when they have different derivations.
            return chunks
                .into_iter()
                .skip(1)
                .fold(first, |mut combined, current| {
                    for (source, mut rows) in current {
                        combined.entry(source).or_default().append(&mut rows);
                    }
                    combined
                });
        }
    }
    collect(occurrences)
}

fn static_tail_starts(
    resolution: &mut StaticResolution,
    alias: Option<usize>,
    value_qualifier: Option<usize>,
) -> [Option<usize>; 67] {
    [
        resolution.late_supplemental_start.take(),
        resolution.python_reassignment_start.take(),
        resolution.python_capture_start.take(),
        resolution.python_receiver_start.take(),
        resolution.python_variadic_start.take(),
        resolution.python_initializer_start.take(),
        resolution.python_quoted_type_start.take(),
        resolution.python_overload_parameter_start.take(),
        resolution.file_module_start.take(),
        resolution.file_module_qualifier_start.take(),
        resolution.literal_start.take(),
        resolution.callback_parameter_start.take(),
        resolution.overload_parameter_start.take(),
        resolution.javascript_method_parameter_start.take(),
        resolution.scoped_javascript_function_start.take(),
        resolution.scoped_javascript_lexical_start.take(),
        resolution.typescript_type_parameter_start.take(),
        resolution.javascript_shorthand_parameter_start.take(),
        resolution.javascript_wrapped_parameter_start.take(),
        resolution.javascript_destructured_parameter_start.take(),
        resolution.typescript_union_property_start.take(),
        resolution.typescript_method_type_parameter_start.take(),
        resolution.typescript_function_type_parameter_start.take(),
        resolution.typescript_destructured_parameter_start.take(),
        alias,
        resolution.rust_receiver_start.take(),
        resolution.rust_generic_start.take(),
        resolution.rust_library_root_start.take(),
        resolution.rust_crate_paths_start.take(),
        resolution.rust_crate_visibility_start.take(),
        resolution.rust_argument_value_start.take(),
        resolution.rust_import_qualifier_start.take(),
        resolution.rust_shorthand_start.take(),
        resolution.rust_shared_start.take(),
        resolution.rust_parent_module_start.take(),
        resolution.python_comprehension_start.take(),
        resolution.javascript_callback_pattern_start.take(),
        resolution.javascript_lexical_alias_call_start.take(),
        resolution.javascript_assigned_member_start.take(),
        resolution.typescript_signature_type_parameter_start.take(),
        resolution.typescript_local_export_start.take(),
        value_qualifier,
        resolution
            .typescript_declared_signature_type_parameter_start
            .take(),
        resolution.typescript_inference_parameter_start.take(),
        resolution.python_property_receiver_start.take(),
        resolution.python_annotation_qualifier_start.take(),
        resolution.python_direct_annotation_qualifier_start.take(),
        resolution.python_wildcard_module_start.take(),
        resolution.python_legacy_annotation_qualifier_start.take(),
        resolution.python_loop_read_start.take(),
        resolution.commonjs_export_import_start.take(),
        resolution.typescript_incomplete_local_export_start.take(),
        resolution.typescript_imported_export_start.take(),
        resolution.typescript_inline_import_type_start.take(),
        resolution.commonjs_argument_import_start.take(),
        resolution.typescript_inline_import_module_start.take(),
        resolution.typescript_namespace_type_start.take(),
        resolution.javascript_wrapped_arrow_read_start.take(),
        resolution.typescript_enum_qualifier_start.take(),
        resolution.javascript_call_object_selector_start.take(),
        resolution.typescript_namespace_local_export_start.take(),
        resolution.python_dataclass_initializer_start.take(),
        resolution.python_assignment_expression_start.take(),
        resolution.typescript_property_selector_start.take(),
        resolution.python_lambda_parameter_start.take(),
        resolution.typescript_keyof_member_start.take(),
        resolution.typescript_conditional_keyof_member_start.take(),
    ]
}

#[derive(Clone, Copy)]
struct StaticBatch<'a> {
    internal: OccurrenceRange<'a>,
    external: &'a [ExternalOccurrence],
    mode: FileModuleReference,
}

const STATIC_BATCHES: usize = 72;

fn static_batches(resolution: &mut StaticResolution) -> [StaticBatch<'_>; STATIC_BATCHES] {
    let late_external_start = resolution
        .late_external_start
        .take()
        .unwrap_or(resolution.external.len());
    let supplemental_start = resolution.supplemental_start.take();
    let (value_qualifier, value_qualifier_external) = resolution
        .python_value_qualifier_start
        .take()
        .map_or((None, late_external_start), |(internal, external)| {
            (Some(internal), external)
        });
    let (alias, alias_external) = resolution
        .rust_extern_alias_start
        .take()
        .map_or((None, value_qualifier_external), |(internal, external)| {
            (Some(internal), external)
        });
    let tail_starts = static_tail_starts(resolution, alias, value_qualifier);
    let mut boundaries = [0; STATIC_BATCHES + 1];
    let end = resolution.occurrences.len();
    let scoped_alias = resolution.python_scoped_alias_start.take().unwrap_or(end);
    let mut next = resolution
        .javascript_returned_local_call_start
        .take()
        .unwrap_or(scoped_alias);
    boundaries[STATIC_BATCHES] = end;
    boundaries[STATIC_BATCHES - 1] = scoped_alias;
    boundaries[STATIC_BATCHES - 2] = next;
    boundaries[STATIC_BATCHES - 3] = next;
    for (boundary, start) in boundaries[2..STATIC_BATCHES - 3]
        .iter_mut()
        .zip(tail_starts)
        .rev()
    {
        next = start.unwrap_or(next);
        *boundary = next;
    }
    let (internal, external) = supplemental_start.unwrap_or((boundaries[2], alias_external));
    boundaries[1] = internal;
    let (earlier_external, late_external) = resolution.external.split_at(late_external_start);
    let (ordinary_external, qualifier_external_rows) =
        earlier_external.split_at(value_qualifier_external);
    let (incumbent_external, alias_external_rows) = ordinary_external.split_at(alias_external);
    let (primary_external, supplemental_external) = incumbent_external.split_at(external);
    let mut batches = std::array::from_fn(|index| {
        let rows = resolution
            .occurrences
            .range(boundaries[index]..boundaries[index + 1]);
        StaticBatch {
            internal: rows,
            external: &[],
            mode: match index {
                10 => FileModuleReference::Specifier,
                11 | 42 => FileModuleReference::Binding,
                52 => FileModuleReference::CommonJsExportImport,
                53 => FileModuleReference::IncompleteLocalExport,
                54 => FileModuleReference::ImportedExportSelector,
                55 => FileModuleReference::InlineImportType,
                56 => FileModuleReference::CommonJsArgumentImport,
                57 => FileModuleReference::InlineImportModule,
                _ => FileModuleReference::None,
            },
        }
    });
    batches[0].external = primary_external;
    batches[1].external = supplemental_external;
    batches[26].external = alias_external_rows;
    batches[43].external = qualifier_external_rows;
    batches[STATIC_BATCHES - 3].external = late_external;
    // New ECMAScript references use the capacity left by the earlier stages.
    batches[15..36].rotate_left(11);
    // Preserve the established Rust and ECMAScript order ahead of newer Rust sites.
    batches[10..22].rotate_left(5);
    batches
}

impl EdgeStore {
    fn add_batches(
        &mut self,
        spans: &DefinitionSpans,
        batches: &[StaticBatch<'_>; STATIC_BATCHES],
        edges_max: usize,
    ) -> bool {
        if batches
            .iter()
            .all(|batch| batch.internal.is_empty() && batch.external.is_empty())
        {
            return false;
        }
        let existing = self.outgoing.values().map(|rows| rows.len()).sum::<usize>();
        let mut remaining = edges_max.saturating_sub(existing);
        let mut changed = false;
        let mut batches = batches.map(|batch| {
            let mut collected =
                collect_occurrence_edges(batch.internal, spans, &self.edge_modules, batch.mode);
            admit_external(batch.external, spans, &self.edge_modules, &mut collected);
            collected
        });
        self.deduplicate_static_batches(&mut batches);
        let outgoing = Arc::make_mut(&mut self.outgoing);
        let incoming = Arc::make_mut(&mut self.incoming);
        for (from, mut edges) in batches.into_iter().flatten() {
            let fits = edges.len().min(remaining);
            self.dropped_edges = self
                .dropped_edges
                .saturating_add(u64::try_from(edges.len() - fits).unwrap_or(u64::MAX));
            remaining -= fits;
            changed |= fits > 0;
            if fits > 0 && fits < edges.len() {
                // Give edges within the source namespace priority in a partial batch.
                let namespace_len = from.path().module().len();
                edges.sort_by_cached_key(|edge| {
                    edge.to.path().module().len() != namespace_len
                        || shared_namespace_len(from, &edge.to, namespace_len) != namespace_len
                });
            }
            edges.truncate(fits);
            if edges.is_empty() {
                continue;
            }
            // The admitted list becomes the outgoing list's tail: one copy per direction.
            for edge in &edges {
                Arc::make_mut(incoming.entry(edge.to.clone()).or_default()).push(edge.clone());
            }
            Arc::make_mut(outgoing.entry(from.clone()).or_default()).append(&mut edges);
        }
        changed
    }

    fn deduplicate_static_batches(&self, batches: &mut [BTreeMap<&SymbolAddress, Vec<Edge>>]) {
        for position in 0..batches.len() {
            let (prior, next) = batches.split_at_mut(position);
            let mut earlier = Vec::with_capacity(prior.len().saturating_add(1));
            for (from, edges) in &mut next[0] {
                edges.sort_by(edge_order);
                edges.dedup();
                earlier.extend(
                    std::iter::once(self.outgoing(from))
                        .chain(
                            prior
                                .iter()
                                .filter_map(|batch| batch.get(from).map(Vec::as_slice)),
                        )
                        .filter(|edges| !edges.is_empty()),
                );
                // A shared row counts in the first batch even when the cap drops it.
                edges.retain(|edge| {
                    earlier.iter().all(|earlier| {
                        earlier
                            .binary_search_by(|other| edge_order(other, edge))
                            .is_err()
                    })
                });
                earlier.clear();
            }
        }
    }

    /// Builds the adjacency from every reference in `graph`, capped at
    /// [`EDGES_MAX`].
    #[must_use]
    pub fn build(graph: &NormalizedGraph) -> Self {
        Self::build_capped(graph, EDGES_MAX)
    }

    /// Builds adjacency under the caller's edge cap, reporting every omitted edge.
    /// A zero cap publishes no edges.
    #[must_use]
    pub fn build_capped(graph: &NormalizedGraph, edges_max: usize) -> Self {
        Self::build_placed(graph, BTreeMap::new(), edges_max)
    }

    /// Builds graph adjacency whose units' modules are `modules` where placement
    /// established one, else the shared namespace of the unit's declarations.
    pub(crate) fn build_placed(
        graph: &NormalizedGraph,
        modules: BTreeMap<SourceUnitId, SymbolAddress>,
        edges_max: usize,
    ) -> Self {
        let (mut store, _) = Self::build_with_spans(graph, modules, edges_max, None);
        store.sort_adjacency(false, false);
        store
    }

    /// Builds graph adjacency and adds static edges with the same definition spans.
    #[cfg(test)]
    pub(crate) fn build_resolving(
        graph: &NormalizedGraph,
        modules: BTreeMap<SourceUnitId, SymbolAddress>,
        edges_max: usize,
        resolve: impl FnOnce() -> StaticResolution + Send,
    ) -> (Self, StaticResolution) {
        let (edges, resolution, _) =
            Self::build_resolving_definitions(graph, modules, edges_max, None, resolve);
        (edges, resolution)
    }

    pub(crate) fn build_resolving_definitions(
        graph: &NormalizedGraph,
        modules: BTreeMap<SourceUnitId, SymbolAddress>,
        edges_max: usize,
        reuse: Option<&DefinitionReuse>,
        resolve: impl FnOnce() -> StaticResolution + Send,
    ) -> (Self, StaticResolution, UnitDefinitions) {
        let graph_edges = || {
            let (mut store, spans) = Self::build_with_spans(graph, modules, edges_max, reuse);
            sort_edges(&mut store.outgoing, false);
            (store, spans)
        };
        #[cfg(feature = "parallel")]
        let ((mut store, mut spans), mut resolution) = rayon::join(graph_edges, resolve);
        #[cfg(not(feature = "parallel"))]
        let ((mut store, mut spans), mut resolution) = (graph_edges(), resolve());
        store.resolution_ended = resolution.ended;
        let batches = static_batches(&mut resolution);
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_adjacency",
            {
                spans.adjacency = reuse.and_then(|input| {
                    incremental::build(
                        &mut store,
                        &spans.spans,
                        &batches,
                        edges_max,
                        input
                            .previous
                            .as_ref()
                            .and_then(|prior| prior.adjacency.as_deref()),
                    )
                });
                if spans.adjacency.is_none() {
                    let changed = store.add_batches(&spans.spans, &batches, edges_max);
                    store.sort_adjacency(changed, !changed);
                }
            }
        );
        (store, resolution, spans)
    }

    fn sort_adjacency(&mut self, deduplicate: bool, outgoing_sorted: bool) {
        if outgoing_sorted {
            sort_edges(&mut self.incoming, deduplicate);
            return;
        }
        #[cfg(feature = "parallel")]
        rayon::join(
            || sort_edges(&mut self.outgoing, deduplicate),
            || sort_edges(&mut self.incoming, deduplicate),
        );
        #[cfg(not(feature = "parallel"))]
        {
            sort_edges(&mut self.outgoing, deduplicate);
            sort_edges(&mut self.incoming, deduplicate);
        }
    }

    fn build_with_spans(
        graph: &NormalizedGraph,
        modules: BTreeMap<SourceUnitId, SymbolAddress>,
        edges_max: usize,
        reuse: Option<&DefinitionReuse>,
    ) -> (Self, UnitDefinitions) {
        let definitions = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.edge_definitions",
            {
                reuse
                    .and_then(|input| UnitDefinitions::reuse(graph, input))
                    .unwrap_or_else(|| UnitDefinitions::build(graph))
            }
        );
        let mut edge_modules = definitions.edge_modules.clone();
        // A declaration can belong to a type of another module, so the module placement
        // established decides before the common parent of the declarations.
        edge_modules.extend(modules);
        let mut outgoing: BTreeMap<SymbolAddress, Vec<Edge>> = BTreeMap::new();
        let mut incoming: BTreeMap<SymbolAddress, Vec<Edge>> = BTreeMap::new();
        let mut budget = LoopBudget::new(edges_max);
        let mut dropped_edges: u64 = 0;
        for reference in graph.references() {
            let Some(from) = definitions
                .spans
                .resolve(&edge_modules, reference.binding())
            else {
                continue;
            };
            let kind = role_kind(reference.role());
            for edge in reference_edges(reference, from, kind) {
                match budget.consume() {
                    Ok(()) => {
                        outgoing
                            .entry(edge.from.clone())
                            .or_default()
                            .push(edge.clone());
                        incoming.entry(edge.to.clone()).or_default().push(edge);
                    }
                    Err(_exhausted) => dropped_edges += 1,
                }
            }
        }
        for edge in graph.edges() {
            let Some(from) = graph.identity_for(edge.source().reference()) else {
                continue;
            };
            let NormalizedTarget::Symbol(to) = edge.target() else {
                continue;
            };
            let Some(occurrence) = edge.occurrence() else {
                continue;
            };
            let Some(derivation) = edge
                .derivation()
                .filter(|derivation| *derivation != rift_protocol::read::EdgeDerivation::Heuristic)
            else {
                continue;
            };
            match budget.consume() {
                Ok(()) => {
                    let edge = Edge {
                        from: from.clone(),
                        to: to.clone(),
                        kind: crate::analyzer::edge_kind(edge.kind()),
                        occurrence: occurrence.clone(),
                        target: TargetEvidence::new(edge.target_source(), None, None),
                        static_callee: None,
                        derivation,
                        from_graph: true,
                        file_module_reference: FileModuleReference::None,
                    };
                    outgoing.entry(from.clone()).or_default().push(edge.clone());
                    incoming.entry(to.clone()).or_default().push(edge);
                }
                Err(_) => dropped_edges += 1,
            }
        }
        (
            Self {
                outgoing: Arc::new(
                    outgoing
                        .into_iter()
                        .map(|(key, rows)| (key, Arc::new(rows)))
                        .collect(),
                ),
                incoming: Arc::new(
                    incoming
                        .into_iter()
                        .map(|(key, rows)| (key, Arc::new(rows)))
                        .collect(),
                ),
                dropped_edges,
                resolution_ended: false,
                edge_modules,
            },
            definitions,
        )
    }

    /// Canonical source module used by references outside every declaration.
    #[must_use]
    pub fn edge_module(&self, unit: &SourceUnitId) -> Option<&SymbolAddress> {
        self.edge_modules.get(unit)
    }

    /// Binds the selected package release on both directions of the same captured rows.
    pub(crate) fn bind_package_release(
        &mut self,
        revision: &rift_protocol::revision::Revision,
        targets: &BTreeSet<&SymbolAddress>,
    ) {
        let revision = Arc::new(revision.clone());
        let needs_release =
            |edge: &Edge| edge.target_revision().is_none() && targets.contains(&edge.to);
        for adjacency in [&mut self.outgoing, &mut self.incoming] {
            for rows in Arc::make_mut(adjacency).values_mut() {
                if !rows.iter().any(&needs_release) {
                    continue;
                }
                let rows = Arc::make_mut(rows);
                for edge in rows.iter_mut().filter(|edge| needs_release(edge)) {
                    let target = edge.target.get_or_insert_default();
                    Arc::make_mut(target).revision = Some(Arc::clone(&revision));
                }
                rows.sort_by(edge_order);
            }
        }
    }

    /// Every captured edge, ordered by source and target.
    pub fn edges(&self) -> impl Iterator<Item = &Edge> {
        self.outgoing.values().flat_map(|edges| edges.iter())
    }

    /// Edges starting at `from`, in deterministic order. Empty when `from` has none.
    #[must_use]
    pub fn outgoing(&self, from: &SymbolAddress) -> &[Edge] {
        self.outgoing.get(from).map_or(&[], |rows| rows.as_slice())
    }

    /// Edges pointing at `to`, in deterministic order. Empty when `to` has none.
    #[must_use]
    pub fn incoming(&self, to: &SymbolAddress) -> &[Edge] {
        self.incoming.get(to).map_or(&[], |rows| rows.as_slice())
    }

    /// Whether every eligible reference became an edge. `false` once building stopped at
    /// the configured edge cap, or static resolution ended on a work budget.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.dropped_edges == 0 && !self.resolution_ended
    }

    /// Whether this store holds no edges at all. `outgoing` and `incoming` always gain an
    /// entry together per edge, so one map empty means both are.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.outgoing.is_empty()
    }

    /// Edges building skipped once the cap was crossed.
    #[must_use]
    pub const fn dropped_edges(&self) -> u64 {
        self.dropped_edges
    }
}

fn sort_edges(edges: &mut Adjacency, deduplicate: bool) {
    for edges in Arc::make_mut(edges).values_mut() {
        let edges = Arc::make_mut(edges);
        edges.sort_by(edge_order);
        if deduplicate {
            edges.dedup();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use rift_core::{
        Contribution, ContributionKey, ContributionOrigin, ContributionReference,
        DeclarationBinding, ExactKind, IndexRevision, Language, PortableSymbolFacts, ProviderId,
        ProviderRevision, ProviderSymbolId, SourceApplicability, SourceKind, SourceLocation,
        SourcePath, SourceRange, SourceResolverId, SourceRevision, SourceUnitId, TreeRevision,
    };
    use rift_protocol::identity::SymbolAddress;
    use rift_provider::{
        NormalizedGraph, Normalizer, ProviderPublication, PublicationLimits, PublicationSet,
    };

    use super::{EdgeKind, EdgeStore, ReferenceRole, role_kind};

    fn provider(value: &str) -> ProviderId {
        ProviderId::new(value).expect("fixture provider identity")
    }

    fn source_unit(path: &str) -> SourceUnitId {
        SourceUnitId::new(
            SourceResolverId::new("project").expect("fixture resolver identity"),
            SourcePath::new(path).expect("fixture source path"),
        )
        .expect("fixture source unit")
    }

    fn binding(path: &str, start: u64, end: u64) -> DeclarationBinding {
        DeclarationBinding::new(
            source_unit(path),
            SourceRange::new(start, end).expect("fixture range"),
        )
    }

    fn exact() -> SourceApplicability {
        SourceApplicability::Exact {
            source_revision: SourceRevision::new(1).expect("fixture source revision"),
            tree_revision: TreeRevision::new(1).expect("fixture tree revision"),
        }
    }

    fn authored_origin() -> ContributionOrigin {
        ContributionOrigin::new(
            Some(SourceLocation::Project { package: None }),
            SourceKind::Authored,
        )
        .expect("fixture origin")
    }

    fn fixture_symbol(name: &str) -> SymbolAddress {
        let identity = crate::PackageAnalyzer::symbol_address(
            &(rift_protocol::identity::SymbolNamespace::Local),
            &Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["fixture".to_owned()],
                vec![name.to_owned()],
            ),
        )
        .expect("canonical fixture identity");
        SymbolAddress::parse(identity.as_str()).expect("fixture symbol")
    }

    /// One definition contribution: an established identity, anchored at `range` in `path`.
    fn definition(symbol: &str, identity: &str, path: &str, range: (u64, u64)) -> Contribution {
        definition_with_anchor(symbol, Some(identity), path, range)
    }

    fn definition_with_anchor(
        symbol: &str,
        anchor: Option<&str>,
        path: &str,
        range: (u64, u64),
    ) -> Contribution {
        let name = anchor.unwrap_or(symbol);
        let facts = PortableSymbolFacts::new(
            Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            name,
            name,
            ExactKind("function".to_owned()),
        );
        let mut builder = Contribution::builder(
            ContributionKey::new(
                provider("syntax"),
                ProviderRevision::new(1).expect("fixture provider revision"),
                ProviderSymbolId::new(symbol).expect("fixture provider symbol"),
            ),
            exact(),
            facts,
            authored_origin(),
        )
        .source(binding(path, range.0, range.1));
        if let Some(anchor) = anchor {
            builder = builder.identity_anchor(SymbolAddress::parse(anchor).expect("fixture FQDN"));
        }
        builder.build().expect("fixture definition contribution")
    }

    /// One reference-only contribution, carrying no facts and no source binding of its own -
    /// production `reference_contributions` builds them the same way.
    fn reference(
        key_symbol: &str,
        occurrence: DeclarationBinding,
        role: ReferenceRole,
        target: &str,
    ) -> Contribution {
        let target = ContributionReference::new(
            provider("syntax"),
            ProviderSymbolId::new(target).expect("fixture target symbol"),
        );
        let semantic = rift_core::SemanticReference::new(occurrence, role, vec![target])
            .expect("fixture semantic reference");
        Contribution::fact_builder(
            ContributionKey::new(
                provider("syntax"),
                ProviderRevision::new(1).expect("fixture provider revision"),
                ProviderSymbolId::new(key_symbol).expect("fixture provider symbol"),
            ),
            exact(),
            authored_origin(),
        )
        .references(vec![semantic])
        .build()
        .expect("fixture reference contribution")
    }

    fn graph(contributions: Vec<Contribution>) -> NormalizedGraph {
        let publication = ProviderPublication::new(
            provider("syntax"),
            ProviderRevision::new(1).expect("fixture provider revision"),
            contributions,
            PublicationLimits::default(),
        )
        .expect("fixture publication");
        let publications = Arc::new(
            PublicationSet::empty(PublicationLimits::default())
                .replaced(publication)
                .expect("fixture publication set"),
        );
        Normalizer::normalize(
            IndexRevision::new(1).expect("fixture index revision"),
            SourceRevision::new(1).expect("fixture source revision"),
            TreeRevision::new(1).expect("fixture tree revision"),
            &publications,
            None,
        )
        .expect("fixture normalized graph")
    }

    #[test]
    fn regrouped_definitions_rebuild_other_units_that_share_an_anchor() {
        use super::{DefinitionReuse, UnitDefinitions};
        let scope = |revision| {
            (
                ProviderRevision::new(revision).expect("provider revision"),
                SourceRevision::new(revision).expect("source revision"),
                TreeRevision::new(revision).expect("tree revision"),
            )
        };
        let publication = |revision, joined| {
            let current = scope(revision);
            let capture = |path, rows: Vec<Contribution>| {
                rift_provider::SourceBlock::new(
                    &provider("syntax"),
                    &source_unit(path),
                    current,
                    rows.into_iter()
                        .map(|row| {
                            row.at_exact_revision((scope(1).1, scope(1).2), current)
                                .expect("exact scope")
                        })
                        .collect(),
                )
                .expect("source block")
            };
            let (left, right, other) = (
                fixture_symbol("Left"),
                fixture_symbol("Right"),
                fixture_symbol("Other"),
            );
            let blocks = vec![
                capture(
                    "changed.rs",
                    vec![
                        definition("a", left.as_str(), "changed.rs", (1, 2)),
                        definition(
                            "b",
                            right.as_str(),
                            "changed.rs",
                            if joined { (1, 2) } else { (3, 4) },
                        ),
                    ],
                ),
                capture(
                    "shared.rs",
                    vec![definition("c", left.as_str(), "shared.rs", (1, 2))],
                ),
                capture(
                    "stable.rs",
                    vec![definition("d", other.as_str(), "stable.rs", (1, 2))],
                ),
            ];
            let limits = PublicationLimits::default();
            let provider = ProviderPublication::from_source_blocks(
                provider("syntax"),
                current,
                blocks,
                limits,
                None,
            )
            .expect("provider");
            Arc::new(
                PublicationSet::empty(limits)
                    .replaced(provider)
                    .expect("publication"),
            )
        };
        let graph = |revision, set: &Arc<PublicationSet>, previous: Option<&NormalizedGraph>| {
            Normalizer::normalize(
                IndexRevision::new(revision).expect("revision"),
                scope(revision).1,
                scope(revision).2,
                set,
                previous,
            )
            .expect("graph")
        };
        let previous = graph(1, &publication(1, false), None);
        let held = Arc::new(UnitDefinitions::build(&previous));
        let now = graph(2, &publication(2, true), Some(&previous));
        assert_eq!(now.group_work(), ("regrouped_binding_merge", 1));
        let result = UnitDefinitions::reuse(
            &now,
            &DefinitionReuse {
                previous: Some(Arc::clone(&held)),
                current: BTreeMap::from([
                    (source_unit("changed.rs"), (0..2, false)),
                    (source_unit("shared.rs"), (2..3, true)),
                    (source_unit("stable.rs"), (3..4, true)),
                ]),
            },
        )
        .expect("unaffected ranges carry");
        assert!(held.shares_spans(&result, &source_unit("stable.rs")));
        assert!(!held.shares_spans(&result, &source_unit("shared.rs")));
        assert_eq!(
            result.edge_modules,
            UnitDefinitions::build(&now).edge_modules
        );
    }

    fn symbol(text: &str) -> SymbolAddress {
        SymbolAddress::parse(text).expect("fixture symbol FQDN")
    }

    #[test]
    fn role_kind_maps_every_reference_role() {
        let cases = [
            (ReferenceRole::Definition, EdgeKind::Declares),
            (ReferenceRole::Read, EdgeKind::Reads),
            (ReferenceRole::Write, EdgeKind::Writes),
            (ReferenceRole::Import, EdgeKind::Imports),
            (ReferenceRole::Call, EdgeKind::Calls),
            (ReferenceRole::Type, EdgeKind::HasType),
            (ReferenceRole::Unknown, EdgeKind::References),
        ];
        for (role, expected) in cases {
            assert_eq!(
                role_kind(role),
                expected,
                "role {role:?} maps to {expected:?}"
            );
        }
    }

    #[test]
    fn reference_inside_a_definition_yields_an_edge_both_directions_agree() {
        let occurrence = binding("src/lib.rs", 30, 35);
        let contributions = vec![
            definition(
                "beta",
                fixture_symbol("beta").as_str(),
                "src/lib.rs",
                (0, 40),
            ),
            definition(
                "alpha",
                fixture_symbol("alpha").as_str(),
                "src/lib.rs",
                (40, 60),
            ),
            reference("beta_ref_alpha", occurrence, ReferenceRole::Call, "alpha"),
        ];
        let store = EdgeStore::build(&graph(contributions));

        let beta = symbol(fixture_symbol("beta").as_str());
        let alpha = symbol(fixture_symbol("alpha").as_str());
        let outgoing = store.outgoing(&beta);
        let incoming = store.incoming(&alpha);
        assert_eq!(outgoing.len(), 1);
        assert_eq!(incoming.len(), 1);
        assert_eq!(outgoing[0], incoming[0]);
        assert_eq!(outgoing[0].from(), &beta);
        assert_eq!(outgoing[0].to(), &alpha);
        assert_eq!(outgoing[0].kind(), EdgeKind::Calls);
        assert!(store.is_complete());
        assert_eq!(store.dropped_edges(), 0);
    }

    #[test]
    fn enclosing_definition_resolution_picks_the_innermost_definition() {
        let occurrence = binding("src/lib.rs", 20, 25);
        let contributions = vec![
            definition(
                "outer",
                fixture_symbol("outer").as_str(),
                "src/lib.rs",
                (0, 60),
            ),
            definition(
                "inner",
                fixture_symbol("inner").as_str(),
                "src/lib.rs",
                (10, 40),
            ),
            definition(
                "helper",
                fixture_symbol("helper").as_str(),
                "src/lib.rs",
                (60, 80),
            ),
            reference(
                "inner_ref_helper",
                occurrence,
                ReferenceRole::Call,
                "helper",
            ),
        ];
        let store = EdgeStore::build(&graph(contributions));

        let outer = symbol(fixture_symbol("outer").as_str());
        let inner = symbol(fixture_symbol("inner").as_str());
        assert!(
            store.outgoing(&outer).is_empty(),
            "the outer definition gets no edge"
        );
        assert_eq!(
            store.outgoing(&inner).len(),
            1,
            "the inner definition gets the edge"
        );
        assert_eq!(store.outgoing(&inner)[0].from(), &inner);
    }

    #[test]
    fn reference_without_an_established_namespace_yields_no_edge() {
        let occurrence = binding("src/lib.rs", 100, 105);
        let alpha = fixture_symbol("alpha");
        let contributions = vec![
            definition("alpha", alpha.as_str(), "src/other.rs", (0, 40)),
            definition_with_anchor("unresolved", None, "src/lib.rs", (0, 40)),
            reference(
                "module_ref_alpha",
                occurrence,
                ReferenceRole::Import,
                "alpha",
            ),
        ];
        let store = EdgeStore::build(&graph(contributions));

        assert!(store.incoming(&alpha).is_empty());
        assert!(store.is_complete());
    }

    #[test]
    fn edge_module_keeps_only_shared_qualified_segments() {
        let path = "src/lib.rs";
        let unit = source_unit(path);
        let cases = [
            (
                "rift://symbol/rust/crate/a%2Fb#one",
                "rift://symbol/rust/crate/a%2Fb#two/child",
                Some("rift://symbol/rust/crate/a%2Fb"),
            ),
            (
                "rift://symbol/rust/crate/mod#one",
                "rift://symbol/rust/crate/modx#two",
                Some("rift://symbol/rust/crate"),
            ),
            (
                "rift://symbol/rust/crate#one",
                "rift://symbol/rust/crate/child#two",
                Some("rift://symbol/rust/crate"),
            ),
            (
                "rift://symbol/rust/one#item",
                "rift://symbol/rust/two#item",
                None,
            ),
            (
                "rift://symbol/rust/crate#one",
                "rift://symbol/rust/crate#two",
                Some("rift://symbol/rust/crate"),
            ),
            (
                "rift://symbol/rust/crate#one",
                "rift://symbol/python/crate#two",
                None,
            ),
            (
                "rift://symbol/typescript/node#one",
                "rift://symbol/typescript/node#two",
                Some("rift://symbol/typescript/node"),
            ),
            (
                "rift://symbol/python/builtins#one",
                "rift://symbol/python/builtins#two",
                Some("rift://symbol/python/builtins"),
            ),
            (
                "rift://symbol/typescript/src/lib.ts#one",
                "rift://symbol/typescript/src/lib.ts#two/child",
                Some("rift://symbol/typescript/src/lib.ts"),
            ),
            (
                "rift://symbol/typescript/src/lib.ts#one",
                "rift://symbol/typescript/src/main.ts#two",
                Some("rift://symbol/typescript/src"),
            ),
            (
                "rift://symbol/typescript/src/lib.ts#one",
                "rift://symbol/typescript/src/lib.ts#two",
                Some("rift://symbol/typescript/src/lib.ts"),
            ),
        ];
        for (left, right, expected) in cases {
            let graph = graph(vec![
                definition("left", left, path, (0, 4)),
                definition("right", right, path, (5, 9)),
            ]);
            assert_eq!(
                EdgeStore::build(&graph)
                    .edge_module(&unit)
                    .map(SymbolAddress::as_str),
                expected
            );
        }
        let graph = graph(vec![
            definition("left", "rift://symbol/rust/crate#one", path, (0, 4)),
            definition_with_anchor("right", None, path, (5, 9)),
        ]);
        assert_eq!(
            EdgeStore::build(&graph)
                .edge_module(&unit)
                .map(SymbolAddress::as_str),
            Some("rift://symbol/rust/crate")
        );
    }

    #[test]
    fn test_edge_module_scope_keeps_import_and_type_occurrences() {
        let alpha = fixture_symbol("alpha");
        let module = symbol("rift://symbol/rust/fixture");
        let store = EdgeStore::build(&graph(vec![
            definition("alpha", alpha.as_str(), "src/lib.rs", (0, 40)),
            reference(
                "edge_import",
                binding("src/lib.rs", 100, 105),
                ReferenceRole::Import,
                "alpha",
            ),
            reference(
                "edge_header",
                binding("src/lib.rs", 110, 115),
                ReferenceRole::Type,
                "alpha",
            ),
        ]));
        let edges = store.incoming(&alpha);
        assert_eq!(edges.len(), 2);
        assert!(edges.iter().all(|edge| edge.from() == &module));
        assert_eq!(store.edge_module(&source_unit("src/lib.rs")), Some(&module));
    }

    #[test]
    fn unresolved_reference_target_yields_no_edge_edge() {
        let caller = fixture_symbol("caller");
        let store = EdgeStore::build(&graph(vec![
            definition("caller", caller.as_str(), "src/lib.rs", (0, 40)),
            reference(
                "caller_ref_missing",
                binding("src/lib.rs", 5, 11),
                ReferenceRole::Call,
                "missing",
            ),
        ]));

        assert!(store.outgoing(&caller).is_empty());
        assert!(store.is_empty());
        assert!(store.is_complete());
    }

    #[test]
    fn definitions_without_adjacency_count_the_publication_only_once_it_is_released() {
        let normalized = graph(vec![definition(
            "alpha",
            fixture_symbol("alpha").as_str(),
            "src/lib.rs",
            (0, 40),
        )]);
        let definitions = super::UnitDefinitions::build(&normalized);
        assert!(definitions.adjacency.is_none());
        let (held, _) = definitions.retained_heap(get_size2::StandardTracker::new());
        assert!(held > 0, "one unit keeps its definition spans");
        drop(normalized);
        let (released, _) = definitions.retained_heap(get_size2::StandardTracker::new());
        assert_eq!(
            released - held,
            std::mem::size_of::<PublicationSet>() + 2 * std::mem::size_of::<usize>(),
        );
    }

    #[test]
    fn building_the_same_graph_twice_produces_equal_stores() {
        let occurrence = binding("src/lib.rs", 30, 35);
        let contributions = vec![
            definition(
                "beta",
                fixture_symbol("beta").as_str(),
                "src/lib.rs",
                (0, 40),
            ),
            definition(
                "alpha",
                fixture_symbol("alpha").as_str(),
                "src/lib.rs",
                (40, 60),
            ),
            reference("beta_ref_alpha", occurrence, ReferenceRole::Call, "alpha"),
        ];
        let normalized = graph(contributions);
        assert_eq!(EdgeStore::build(&normalized), EdgeStore::build(&normalized));
    }

    fn static_rows(
        mut rows: Vec<super::StaticOccurrence>,
        segmented: bool,
    ) -> crate::static_resolution::OccurrenceRows {
        let tail = segmented.then(|| rows.split_off(1));
        let mut rows = crate::static_resolution::OccurrenceRows::from(rows);
        if let Some(tail) = tail {
            let _ = rows.seal();
            rows.extend(tail);
        }
        rows
    }

    #[test]
    fn supplemental_static_edges_use_only_the_capacity_left_by_primary_calls() {
        use super::{StaticOccurrence, StaticResolution};
        use rift_provider::NormalizedTarget;

        let path = "src/lib.rs";
        let alpha = fixture_symbol("alpha");
        let zeta = fixture_symbol("zeta");
        let callee = fixture_symbol("callee");
        let graph = graph(vec![
            definition("alpha", alpha.as_str(), path, (0, 20)),
            definition("zeta", zeta.as_str(), path, (20, 40)),
            definition("callee", callee.as_str(), path, (40, 60)),
        ]);
        let occurrence = |from: &SymbolAddress, start, role| StaticOccurrence {
            binding: binding(path, start, start + 1),
            target: NormalizedTarget::Symbol(callee.clone()),
            target_binding: None,
            source_identity: rift_core::FileDigest::of(b"supplemental fixture"),
            callee_range: rift_syntax::ByteRange {
                start,
                end: start + 1,
            },
            role,
            edge_from: Some(from.clone()),
            edge_kind: None,
        };
        let resolution = |batch_count, segmented| {
            let mut occurrences = vec![
                occurrence(&alpha, 5, ReferenceRole::Call),
                occurrence(&zeta, 25, ReferenceRole::Call),
            ];
            if batch_count >= 2 {
                occurrences.push(occurrence(&alpha, 3, ReferenceRole::Read));
                occurrences.push(occurrence(&zeta, 25, ReferenceRole::Call));
            }
            let late_start = (batch_count >= 3).then_some(occurrences.len());
            if late_start.is_some() {
                occurrences.push(occurrence(&alpha, 2, ReferenceRole::Read));
                occurrences.push(occurrence(&alpha, 3, ReferenceRole::Read));
            }
            let python_reassignment_start = (batch_count >= 4).then_some(occurrences.len());
            if python_reassignment_start.is_some() {
                occurrences.push(occurrence(&alpha, 1, ReferenceRole::Read));
                occurrences.push(occurrence(&alpha, 2, ReferenceRole::Read));
            }
            let python_capture_start = (batch_count >= 5).then_some(occurrences.len());
            if python_capture_start.is_some() {
                occurrences.push(occurrence(&alpha, 0, ReferenceRole::Read));
                occurrences.push(occurrence(&alpha, 1, ReferenceRole::Read));
            }
            let rust_import_qualifier_start = (batch_count >= 6).then_some(occurrences.len());
            if rust_import_qualifier_start.is_some() {
                occurrences.push(occurrence(&alpha, 0, ReferenceRole::Read));
                occurrences.push(occurrence(&alpha, 9, ReferenceRole::Read));
            }
            StaticResolution {
                occurrences: static_rows(occurrences, segmented),
                supplemental_start: (batch_count >= 2).then_some((2, 0)),
                late_supplemental_start: late_start,
                python_reassignment_start,
                python_capture_start,
                rust_import_qualifier_start,
                ..StaticResolution::default()
            }
        };
        let build = |cap, batch_count| {
            let run = |segmented| {
                EdgeStore::build_resolving(&graph, super::BTreeMap::new(), cap, || {
                    resolution(batch_count, segmented)
                })
                .0
            };
            let segmented = run(true);
            assert_eq!(segmented, run(false));
            segmented
        };
        let baseline = build(2, 1);
        assert!(baseline.is_complete());
        assert_eq!(baseline.edges().count(), 2);

        let expanded = build(2, 2);
        assert_eq!(expanded.dropped_edges(), 1);
        assert!(!expanded.is_complete());
        assert_eq!(expanded.outgoing(&zeta), baseline.outgoing(&zeta));
        assert_eq!(expanded.outgoing(&alpha), baseline.outgoing(&alpha));
        assert_eq!(expanded.incoming(&callee), baseline.incoming(&callee));
        assert_eq!(build(1, 2).dropped_edges(), 2);

        let room = build(3, 2);
        assert!(room.is_complete());
        assert_eq!(room.edges().count(), 3);
        assert_eq!(room.outgoing(&alpha).len(), 2);
        assert_eq!(room.outgoing(&zeta), baseline.outgoing(&zeta));

        for batch in 3..=6 {
            let earlier = build(batch, batch - 1);
            assert!(earlier.is_complete());
            let capped = build(batch, batch);
            assert_eq!(capped.dropped_edges(), 1);
            assert!(capped.edges().eq(earlier.edges()));
            let expanded = build(batch + 1, batch);
            assert!(expanded.is_complete());
            assert_eq!(expanded.edges().count(), batch + 1);
        }
    }

    #[test]
    fn captured_adjacency_replaces_old_and_new_endpoints_and_keeps_untouched_buckets() {
        use super::{DefinitionReuse, StaticOccurrence, StaticResolution, UnitDefinitions};
        use rift_provider::NormalizedTarget;

        let from = fixture_symbol("from");
        let original = fixture_symbol("old");
        let replacement = fixture_symbol("new");
        let stable = fixture_symbol("stable");
        let graph = graph(vec![definition("from", from.as_str(), "entry.ts", (1, 60))]);
        let occurrence = |file: &str,
                          endpoint: &rift_protocol::identity::SymbolAddress,
                          offset: u64| StaticOccurrence {
            binding: binding(file, offset, offset + 1),
            target: NormalizedTarget::Symbol(endpoint.clone()),
            target_binding: None,
            source_identity: rift_core::FileDigest::of(b"row"),
            callee_range: rift_syntax::ByteRange {
                start: offset,
                end: offset + 1,
            },
            role: ReferenceRole::Call,
            edge_from: Some(from.clone()),
            edge_kind: None,
        };
        let build = |previous: Option<Arc<UnitDefinitions>>, cap, contents: &[(u8, u64)]| {
            let resolve = || {
                let mut occurrences = contents
                    .iter()
                    .map(|(kind, start)| match kind {
                        0 => occurrence("left.ts", &original, *start),
                        1 => occurrence("left.ts", &replacement, *start),
                        _ => occurrence("right.ts", &stable, *start),
                    })
                    .collect::<Vec<_>>();
                let n = occurrences.len();
                occurrences.extend_from_within(..);
                StaticResolution {
                    occurrences: occurrences.into(),
                    supplemental_start: Some((n, 0)),
                    ..Default::default()
                }
            };
            let (baseline, _) = EdgeStore::build_resolving(&graph, BTreeMap::new(), cap, resolve);
            let (actual, _, spans) = EdgeStore::build_resolving_definitions(
                &graph,
                BTreeMap::new(),
                cap,
                Some(&DefinitionReuse {
                    previous,
                    ..Default::default()
                }),
                resolve,
            );
            assert_eq!(actual, baseline);
            (actual, Arc::new(spans))
        };
        let (first, prior) = build(None, 20, &[(0, 10), (2, 20)]);
        let (same, prior) = build(Some(prior), 20, &[(0, 10), (2, 20)]);
        assert!(Arc::ptr_eq(&first.incoming, &same.incoming));
        let (changed, next) = build(Some(prior), 20, &[(1, 12), (2, 20)]);
        assert!(Arc::ptr_eq(
            &first.incoming[&stable],
            &changed.incoming[&stable]
        ));
        assert!(changed.incoming(&original).is_empty());
        assert_eq!(changed.incoming(&replacement).len(), 1);
        assert_eq!(first.incoming(&original).len(), 1);
        let (removed, last) = build(Some(next), 20, &[(2, 20)]);
        assert!(removed.incoming(&replacement).is_empty());
        assert!(Arc::ptr_eq(
            &changed.incoming[&stable],
            &removed.incoming[&stable]
        ));
        let (_, limited) = build(Some(Arc::clone(&last)), 1, &[(1, 12), (2, 20)]);
        assert!(limited.adjacency.is_none());
        let (_, no_static) = build(Some(last), 20, &[]);
        assert!(no_static.adjacency.is_none());
    }

    fn shared_call_rows(
        unit: &DeclarationBinding,
        target: &SymbolAddress,
    ) -> Arc<Vec<super::StaticOccurrence>> {
        use super::StaticOccurrence;
        use rift_provider::NormalizedTarget;
        Arc::new(vec![
            StaticOccurrence {
                binding: unit.clone(),
                target: NormalizedTarget::Symbol(target.clone()),
                target_binding: None,
                source_identity: rift_core::FileDigest::of(b"input"),
                callee_range: rift_syntax::ByteRange { start: 4, end: 5 },
                role: ReferenceRole::Call,
                edge_from: None,
                edge_kind: None,
            };
            2
        ])
    }

    #[test]
    fn shared_primary_adjacency_requires_the_same_owner_and_rebuilds_external_tail() {
        use super::{DefinitionReuse, StaticResolution, UnitDefinitions};
        use crate::static_resolution::{ExternalOccurrence, OccurrenceRows};

        let unit = binding("module.ts", 4, 5);
        let module = fixture_symbol("module");
        let changed_module = fixture_symbol("moved");
        let target = fixture_symbol("target");
        let late_target = fixture_symbol("late");
        let empty = graph(vec![]);
        let raw = shared_call_rows(&unit, &target);
        let _witness = Arc::downgrade(&raw);
        let build = |prior: Option<Arc<UnitDefinitions>>,
                     owner: &SymbolAddress,
                     external: &SymbolAddress,
                     cap,
                     split: bool,
                     defined: bool| {
            let augmented = defined.then(|| {
                graph(vec![definition(
                    "method",
                    changed_module.as_str(),
                    "module.ts",
                    (0, 8),
                )])
            });
            let graph = augmented.as_ref().unwrap_or(&empty);
            let resolve = || {
                let mut occurrences = OccurrenceRows::default();
                occurrences.append_chunk(Arc::clone(&raw));
                StaticResolution {
                    occurrences,
                    supplemental_start: Some((if split { 1 } else { 2 }, 0)),
                    external: vec![ExternalOccurrence {
                        target_owner: rift_protocol::identity::SymbolNamespace::Local,
                        target_binding: None,
                        target_revision: None,
                        binding: unit.clone(),
                        target: external.clone(),
                        source_identity: rift_core::FileDigest::of(b"fixture"),
                        callee_range: rift_syntax::ByteRange { start: 4, end: 5 },
                        role: ReferenceRole::Read,
                        edge_from: None,
                        edge_kind: None,
                        declared: true,
                    }],
                    ..Default::default()
                }
            };
            let modules = BTreeMap::from([(unit.unit().clone(), owner.clone())]);
            let (stock, _) = EdgeStore::build_resolving(graph, modules.clone(), cap, resolve);
            let (actual, _, defs) = EdgeStore::build_resolving_definitions(
                graph,
                modules,
                cap,
                Some(&DefinitionReuse {
                    previous: prior,
                    ..Default::default()
                }),
                resolve,
            );
            assert_eq!(stock, actual);
            let hits = defs
                .adjacency
                .as_ref()
                .map_or(0, |s| s.carried_static_rows());
            (Arc::new(defs), hits, actual)
        };
        let (initial, _, held) = build(None, &module, &target, 10, false, false);
        let (warm, hits, next) = build(
            Some(Arc::clone(&initial)),
            &module,
            &late_target,
            10,
            false,
            false,
        );
        assert_eq!(hits, 2);
        assert!(held.incoming(&late_target).is_empty());
        assert_eq!(next.incoming(&late_target).len(), 1);
        for (owner, split, defined) in [
            (&changed_module, false, false),
            (&module, true, false),
            (&module, false, true),
        ] {
            assert_eq!(
                build(Some(Arc::clone(&warm)), owner, &target, 10, split, defined).1,
                0
            );
        }
        assert!(
            build(Some(warm), &module, &target, 1, false, false)
                .0
                .adjacency
                .is_none()
        );
    }

    #[test]
    fn captured_adjacency_keeps_ordered_ties_and_priority_from_each_batch() {
        use super::{DefinitionReuse, StaticOccurrence, StaticResolution};
        use rift_provider::NormalizedTarget;

        let from = fixture_symbol("caller");
        let to = fixture_symbol("target");
        let graph = graph(vec![definition("caller", from.as_str(), "a.ts", (1, 100))]);
        let resolve = |reverse: bool, ended| {
            let row = |syntax: bool| StaticOccurrence {
                binding: binding("a.ts", 10, 11),
                target: NormalizedTarget::Symbol(to.clone()),
                target_binding: None,
                source_identity: rift_core::FileDigest::of(b"declaration"),
                callee_range: rift_syntax::ByteRange { start: 10, end: 11 },
                role: ReferenceRole::Call,
                edge_from: Some(from.clone()),
                edge_kind: syntax.then_some(EdgeKind::Calls),
            };
            StaticResolution {
                occurrences: vec![row(reverse), row(!reverse), row(reverse), row(!reverse)].into(),
                supplemental_start: Some((3, 0)),
                ended,
                ..Default::default()
            }
        };
        let mut prior = None;
        for (reverse, ended) in [(false, false), (true, true), (true, false)] {
            let (stock, _) =
                EdgeStore::build_resolving(&graph, BTreeMap::new(), 10, || resolve(reverse, ended));
            let (current, _, definitions) = EdgeStore::build_resolving_definitions(
                &graph,
                BTreeMap::new(),
                10,
                Some(&DefinitionReuse {
                    previous: prior,
                    ..Default::default()
                }),
                || resolve(reverse, ended),
            );
            assert_eq!(current, stock);
            assert_eq!(current.is_complete(), !ended);
            let rows = current.outgoing(&from);
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0], rows[2]);
            assert_ne!(rows[0], rows[1]);
            assert_eq!(current.incoming(&to), rows);
            prior = Some(Arc::new(definitions));
        }
    }

    #[test]
    fn shared_definitions_preserve_capped_graph_and_static_edge_admission() {
        #[cfg(feature = "parallel")]
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("test worker")
            .install(assert_shared_definitions);
        #[cfg(not(feature = "parallel"))]
        assert_shared_definitions();
    }

    fn assert_shared_definitions() {
        use super::{
            DEFINITION_BUILDS, ExternalOccurrence, StaticOccurrence, StaticResolution,
            UnitDefinitions,
        };
        use rift_provider::NormalizedTarget;

        let containing_function = fixture_symbol("caller");
        let call_target = fixture_symbol("called");
        let tied = fixture_symbol("tied");
        let path = "src/lib.rs";
        let graph = graph(vec![
            definition("caller", containing_function.as_str(), path, (10, 40)),
            definition("called", call_target.as_str(), path, (40, 60)),
            definition("tied", tied.as_str(), path, (10, 40)),
            reference(
                "graph_call",
                binding(path, 20, 25),
                ReferenceRole::Call,
                "called",
            ),
            reference(
                "graph_import",
                binding(path, 62, 66),
                ReferenceRole::Import,
                "called",
            ),
        ]);
        let resolution = || {
            let occurrence = |start, end| StaticOccurrence {
                binding: binding(path, start, end),
                target: NormalizedTarget::Symbol(call_target.clone()),
                target_binding: None,
                source_identity: rift_core::FileDigest::of(b"fixture"),
                callee_range: rift_syntax::ByteRange { start, end },
                role: ReferenceRole::Call,
                edge_from: None,
                edge_kind: None,
            };
            StaticResolution {
                occurrences: vec![occurrence(20, 25), occurrence(27, 32), occurrence(2, 6)].into(),
                external: vec![ExternalOccurrence {
                    target_owner: rift_protocol::identity::SymbolNamespace::Local,
                    target_binding: None,
                    target_revision: None,
                    binding: binding(path, 31, 37),
                    target: fixture_symbol("external"),
                    source_identity: rift_core::FileDigest::of(b"fixture"),
                    callee_range: rift_syntax::ByteRange { start: 31, end: 37 },
                    role: ReferenceRole::Call,
                    edge_from: None,
                    edge_kind: None,
                    declared: true,
                }],
                ..StaticResolution::default()
            }
        };
        let module = symbol("rift://symbol/rust/fixture");
        for cap in 0..=6 {
            let before = DEFINITION_BUILDS.get();
            let (shared, _) =
                EdgeStore::build_resolving(&graph, super::BTreeMap::new(), cap, resolution);
            assert_eq!(DEFINITION_BUILDS.get() - before, 1, "cap {cap}");

            let mut separate = EdgeStore::build_capped(&graph, cap);
            let fresh = UnitDefinitions::build(&graph);
            let changed =
                separate.add_batches(&fresh.spans, &super::static_batches(&mut resolution()), cap);
            separate.sort_adjacency(changed, !changed);
            assert_eq!(DEFINITION_BUILDS.get() - before, 3, "cap {cap}");
            assert_eq!(
                shared, separate,
                "ordered edges in both directions at cap {cap}"
            );
            assert_eq!(shared.edges().count(), cap.min(5), "cap {cap}");
            // At zero, the graph edge that would filter the duplicate static call
            // never enters the store. Once both graph edges fit, only five edges remain.
            if cap == 0 {
                assert_eq!(shared.dropped_edges(), 6);
            } else if cap >= 2 {
                assert_eq!(shared.dropped_edges(), 5_u64.saturating_sub(cap as u64));
            }
            assert_eq!(shared.edge_module(&source_unit(path)), Some(&module));
            if cap == 5 {
                let rows = shared.incoming(&call_target);
                let inner = rows
                    .iter()
                    .find(|edge| edge.occurrence().range().start() == 20)
                    .expect("graph call resolves within tied spans")
                    .from();
                assert!(inner == &containing_function || inner == &tied);
                assert!(rows.iter().any(|edge| edge.from() == inner && edge.occurrence().range().start() == 27));
                assert!(
                    rows.iter().any(
                        |edge| edge.from() == &module && edge.occurrence().range().start() == 2
                    )
                );
                assert!(
                    rows.iter()
                        .any(|edge| edge.from() == &module
                            && edge.occurrence().range().start() == 62)
                );
            }
        }
    }

    #[test]
    fn building_stops_at_the_edge_cap_and_reports_the_drop() {
        let contributions = vec![
            definition(
                "beta",
                fixture_symbol("beta").as_str(),
                "src/lib.rs",
                (0, 40),
            ),
            definition(
                "alpha",
                fixture_symbol("alpha").as_str(),
                "src/lib.rs",
                (40, 60),
            ),
            definition(
                "gamma",
                fixture_symbol("gamma").as_str(),
                "src/lib.rs",
                (60, 80),
            ),
            reference(
                "beta_ref_alpha",
                binding("src/lib.rs", 5, 10),
                ReferenceRole::Call,
                "alpha",
            ),
            reference(
                "beta_ref_gamma",
                binding("src/lib.rs", 15, 20),
                ReferenceRole::Call,
                "gamma",
            ),
        ];
        let store = super::EdgeStore::build_capped(&graph(contributions), 1);

        assert!(!store.is_complete());
        assert_eq!(store.dropped_edges(), 1);
        let beta = symbol(fixture_symbol("beta").as_str());
        assert_eq!(
            store.outgoing(&beta).len(),
            1,
            "the cap keeps exactly one edge"
        );
    }

    #[test]
    fn a_self_call_yields_one_edge_listed_in_both_directions() {
        let occurrence = binding("src/lib.rs", 10, 17);
        let contributions = vec![
            definition(
                "recurse",
                fixture_symbol("recurse").as_str(),
                "src/lib.rs",
                (0, 40),
            ),
            reference("self_ref", occurrence, ReferenceRole::Call, "recurse"),
        ];
        let store = EdgeStore::build(&graph(contributions));

        let recurse = symbol(fixture_symbol("recurse").as_str());
        let outgoing = store.outgoing(&recurse);
        let incoming = store.incoming(&recurse);
        assert_eq!(outgoing.len(), 1, "outgoing={outgoing:?}");
        assert_eq!(incoming.len(), 1, "incoming={incoming:?}");
        assert_eq!(outgoing[0], incoming[0]);
        assert_eq!(outgoing[0].from(), outgoing[0].to());
    }

    #[test]
    fn two_call_sites_to_one_target_keep_two_edges_in_occurrence_order() {
        let contributions = vec![
            definition(
                "caller",
                fixture_symbol("caller").as_str(),
                "src/lib.rs",
                (0, 40),
            ),
            definition(
                "callee",
                fixture_symbol("callee").as_str(),
                "src/lib.rs",
                (40, 60),
            ),
            reference(
                "second_site",
                binding("src/lib.rs", 20, 26),
                ReferenceRole::Call,
                "callee",
            ),
            reference(
                "first_site",
                binding("src/lib.rs", 5, 11),
                ReferenceRole::Call,
                "callee",
            ),
        ];
        let store = EdgeStore::build(&graph(contributions));

        let from_symbol = symbol(fixture_symbol("caller").as_str());
        let to_symbol = symbol(fixture_symbol("callee").as_str());
        let outgoing = store.outgoing(&from_symbol);
        assert_eq!(outgoing.len(), 2, "outgoing={outgoing:?}");
        assert!(outgoing.iter().all(|edge| edge.to() == &to_symbol));
        assert_eq!(store.incoming(&to_symbol).len(), 2);
        let positions: Vec<u64> = outgoing
            .iter()
            .map(|edge| edge.occurrence().range().start())
            .collect();
        assert_eq!(
            positions,
            vec![5, 20],
            "edges sharing endpoint and kind order by occurrence position"
        );
    }
}
