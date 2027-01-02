use std::sync::Arc;

mod captured;
pub(crate) mod owners;
mod use_units;
pub use captured::PreparedProjectSemantics;
pub use use_units::{UseUnits, in_project};

use rift_core::{
    ContributionReference, IndexRevision, ProjectPath, ProviderId, ProviderRevision,
    ProviderSymbolId, SourceRevision, TreeRevision,
};
use rift_error::{ErrorContext, ErrorValue, RiftError};
use rift_protocol::language::ShippedLanguage;
use rift_provider::{
    AssembledSymbol, NormalizedGraph, Normalizer, PublicationSet, SymbolAssembler,
};
use rift_syntax::{
    DocumentPlacement, SYNTAX_PROVIDER_ID, SyntaxDocument, SyntaxFacts, SyntaxPublicationBuilder,
};

use crate::static_resolution::{
    StaticOccurrence, StaticReplay, StaticReplaySource, StaticResolution, StaticSource,
};

/// One syntax document and the placement its declarations are filed under.
#[derive(Debug)]
pub struct PlacedDocument<'a> {
    /// The parsed document.
    pub document: &'a SyntaxDocument,
    /// The unit, origin, and identity path its declarations carry.
    pub placement: DocumentPlacement,
}

/// Path-independent syntax facts and the placement their declarations are filed under.
#[derive(Debug)]
pub struct PlacedFacts<'a> {
    /// Compact syntax facts for one parsed source file.
    pub facts: &'a SyntaxFacts,
    /// Project-relative source path used for error and bound reporting.
    pub path: &'a ProjectPath,
    /// The unit, origin, and identity path the declarations carry.
    pub placement: DocumentPlacement,
}

/// One directory builder per publication. Only the handoff holds the mutex.
#[derive(Debug, Default)]
struct UsePreparation {
    building: std::sync::Mutex<bool>,
    finished: std::sync::Condvar,
}

struct UseBuilder<'a>(&'a UsePreparation);

impl UsePreparation {
    fn acquire(&self, cancelled: &dyn Fn() -> bool) -> Option<UseBuilder<'_>> {
        while !cancelled() {
            let mut building = self
                .building
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*building {
                *building = true;
                return Some(UseBuilder(self));
            }
            // Completion wakes all readers. Shutdown can only be observed by polling.
            let _wait = self
                .finished
                .wait_timeout(building, std::time::Duration::from_millis(10));
        }
        None
    }
}

impl Drop for UseBuilder<'_> {
    fn drop(&mut self) {
        *self
            .0
            .building
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        self.0.finished.notify_all();
    }
}

/// Contribution graph captured by one workspace index publication.
#[derive(Debug)]
pub struct WorkspaceSemantics {
    graph: NormalizedGraph,
    modules:
        std::collections::BTreeMap<rift_core::SourceUnitId, rift_protocol::identity::SymbolAddress>,
    syntax_provider: ProviderId,
    rust_target: Option<&'static str>,
    static_resolution: StaticResolution,
    static_occurrence_order: Arc<crate::static_resolution::UsageOrder>,
    /// External occurrences by target, then position.
    external_occurrence_order: ExternalOrder,
    /// Static-use rows by the file that states them, made on the first read by file.
    static_use_files: Arc<FileRuns>,
    /// How many files of each caller language state a call without a target, counted on the
    /// first read.
    static_call_gaps: std::sync::OnceLock<std::collections::BTreeMap<ShippedLanguage, usize>>,
    /// How many static uses each file retains, counted on the first read of any count.
    static_use_file_counts:
        std::sync::OnceLock<std::collections::BTreeMap<rift_core::SourceUnitId, usize>>,
    /// The files that state the uses of each declaration file, address and owner, made on
    /// the first read by symbol.
    use_units: std::sync::OnceLock<UseUnits>,
    use_preparation: UsePreparation,
    /// The files that state the uses of each project file, made behind the publication or by
    /// the first edit over it.
    file_users: std::sync::OnceLock<use_units::FileUsers>,
    outside_modules: std::collections::BTreeSet<rift_core::SourceUnitId>,
    rust_crates: std::collections::BTreeMap<rift_core::SourceUnitId, String>,
    /// The files whose rows differ from those of the base this publication lies over.
    apart: captured::RowsApart,
    binding_dependents: Arc<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>>,
    captured_sources: captured::AdmittedSources,
    /// The TypeScript configurations of the captured workspace.
    typescript_resolution: Arc<crate::analyzer::module::typescript::ResolutionModes>,
    /// The Cargo manifests of the captured workspace, held for the next publication.
    cargo_manifests: Arc<crate::analyzer::module::CargoManifests>,
    rust_module_cache: Option<Arc<crate::analyzer::module::RustModuleCache>>,
    typescript_module_cache: Option<Arc<crate::analyzer::module::TypeScriptModuleCache>>,
    python_module_cache: Option<Arc<crate::analyzer::module::PythonModuleCache>>,
    /// The tree the build of an overlay's own files placed them in; the build of the whole
    /// tree takes the placements over.
    placed_tree: Option<captured::PlacedTree>,
    /// What the modules were prepared from beside the files, for the next publication.
    placed_context: Option<Arc<captured::PlacedContext>>,
    /// How many files the build of this publication placed.
    #[cfg(test)]
    placed_files: usize,
    definitions: Arc<owners::UnitDefinitions>,
    /// The files whose rows an overlay read takes from this publication; `None` for a
    /// publication that answers for every file it states.
    answered: Option<Arc<std::collections::BTreeSet<String>>>,
}

/// One established usage and the physical declaration its resolver selected.
#[derive(Clone, Debug)]
pub struct StaticUsage<'a> {
    /// Parent occurrence and source unit.
    pub binding: &'a rift_core::DeclarationBinding,
    /// Byte range of the target token in the source.
    pub range: rift_syntax::ByteRange,
    /// Identity key of the captured source.
    pub file_key: rift_core::FileKey,
    /// Role the resolver established at the source token.
    pub role: rift_core::ReferenceRole,
    /// Target declaration address when it was established by the resolver.
    pub target_source: Option<&'a rift_core::DeclarationBinding>,
    /// The package or runtime selected by this use, even without a known release.
    pub target_owner: Option<&'a rift_protocol::identity::SymbolNamespace>,
    /// Selected release when an admitted publication named the target.
    pub target_revision: Option<&'a rift_protocol::revision::Revision>,
}

/// File module interpretation established by a static resolution batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileModuleUse {
    /// An ordinary static use.
    None,
    /// A checked module binding.
    Binding,
    /// A written module specifier.
    Specifier,
    /// A `CommonJS` load in an exported binding.
    CommonJsExportImport,
    /// A local selector in an incomplete declaration file.
    IncompleteLocalExport,
    /// An export selector naming an imported declaration.
    ImportedExportSelector,
    /// A qualifier in an inline TypeScript import type.
    InlineImportType,
    /// A `CommonJS` load used as a call argument.
    CommonJsArgumentImport,
    /// A module specifier in an inline TypeScript import type.
    InlineImportModule,
}

/// One run of consecutive static-use rows that one file states in one resolution batch.
#[derive(Debug, Clone)]
struct UseRun {
    /// The batch of [`StaticResolution::batches`] that holds the rows.
    batch: usize,
    /// Whether the positions name external occurrences.
    external: bool,
    /// Positions among the static or the external occurrences.
    rows: std::ops::Range<usize>,
    /// File module interpretation of the batch.
    mode: FileModuleUse,
}

/// Adds one run per stretch of consecutive rows of one file, `start` being the position
/// of the first row.
fn file_use_runs<'a>(
    files: &mut std::collections::BTreeMap<rift_core::SourceUnitId, Vec<UseRun>>,
    units: impl Iterator<Item = (&'a rift_core::SourceUnitId, usize)>,
    start: usize,
    run: impl Fn(std::ops::Range<usize>) -> UseRun,
) {
    let mut open: Option<(&rift_core::SourceUnitId, usize)> = None;
    let mut end = start;
    let mut close = |unit: &rift_core::SourceUnitId, rows| match files.get_mut(unit) {
        Some(runs) => runs.push(run(rows)),
        None => {
            files.insert(unit.clone(), vec![run(rows)]);
        }
    };
    for (unit, width) in units {
        match open {
            Some((current, _)) if current == unit => {}
            Some((current, first)) => {
                close(current, first..end);
                open = Some((unit, end));
            }
            None => open = Some((unit, end)),
        }
        end += width;
    }
    if let Some((current, first)) = open {
        close(current, first..end);
    }
}

/// Whether two publications state the same rows of one file, in the same order. A replayed
/// row is the base's own, so most compare by address alone.
fn same_rows<'a, Row: PartialEq + 'a>(
    mut own: impl Iterator<Item = (FileModuleUse, &'a Row)>,
    mut base: impl Iterator<Item = (FileModuleUse, &'a Row)>,
) -> bool {
    loop {
        match (own.next(), base.next()) {
            (None, None) => return true,
            (Some((own_mode, own)), Some((base_mode, base)))
                if own_mode == base_mode && (std::ptr::eq(own, base) || own == base) => {}
            _ => return false,
        }
    }
}

fn internal_use<'a>(
    row: &'a crate::static_resolution::StaticOccurrence,
    file_module: FileModuleUse,
    resolved_modules: &'a std::collections::BTreeMap<
        rift_core::SourceUnitId,
        rift_protocol::identity::SymbolAddress,
    >,
) -> StaticUse<'a> {
    use rift_protocol::read::EdgeDerivation;
    StaticUse {
        source: &row.binding,
        callee: (row.role == rift_core::ReferenceRole::Call).then_some(row.callee_range),
        kind: row
            .edge_kind
            .unwrap_or_else(|| crate::static_resolution::role_kind(row.role)),
        derivation: if row.edge_kind.is_some() {
            EdgeDerivation::Syntax
        } else {
            EdgeDerivation::Resolution
        },
        owner: row.edge_from.as_ref(),
        owner_module: match row.edge_from {
            Some(_) => None,
            None => resolved_modules.get(row.binding.unit()),
        },
        target: row.target.clone(),
        target_owner: None,
        target_source: row.target_binding.as_ref(),
        target_revision: None,
        file_module,
    }
}

fn external_use<'a>(
    row: &'a crate::static_resolution::ExternalOccurrence,
    resolved_modules: &'a std::collections::BTreeMap<
        rift_core::SourceUnitId,
        rift_protocol::identity::SymbolAddress,
    >,
) -> StaticUse<'a> {
    use rift_protocol::read::EdgeDerivation;
    StaticUse {
        source: &row.binding,
        callee: (row.role == rift_core::ReferenceRole::Call).then_some(row.callee_range),
        kind: row
            .edge_kind
            .unwrap_or_else(|| crate::static_resolution::role_kind(row.role)),
        derivation: if row.declared {
            EdgeDerivation::Resolution
        } else {
            EdgeDerivation::Syntax
        },
        owner: row.edge_from.as_ref(),
        owner_module: match row.edge_from {
            Some(_) => None,
            None => resolved_modules.get(row.binding.unit()),
        },
        target: rift_provider::NormalizedTarget::Symbol(row.target.clone()),
        target_owner: Some(&row.target_owner),
        target_source: row.target_binding.as_ref(),
        target_revision: row.target_revision.as_ref(),
        file_module: FileModuleUse::None,
    }
}

/// Original static use before adjacency projection or span deduplication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticUse<'a> {
    /// Exact source expression and physical unit.
    pub source: &'a rift_core::DeclarationBinding,
    /// Exact callee bytes of a call, explicitly linked to this expression by the resolver.
    pub callee: Option<rift_syntax::ByteRange>,
    /// The relation the resolver or syntax established.
    pub kind: rift_protocol::read::EdgeKind,
    /// `syntax` for a structural relation, `resolution` for a resolved reference.
    pub derivation: rift_protocol::read::EdgeDerivation,
    /// Owner the syntax names explicitly, before the enclosing declaration.
    pub owner: Option<&'a rift_protocol::identity::SymbolAddress>,
    /// Module of the one placement this use was resolved in, when its source has several
    /// placements and the use names no owner. The enclosing declaration of that placement
    /// alone owns the use.
    pub owner_module: Option<&'a rift_protocol::identity::SymbolAddress>,
    /// Established target, before selection by logical address.
    pub target: rift_provider::NormalizedTarget,
    /// Publication owner established for an external target.
    pub target_owner: Option<&'a rift_protocol::identity::SymbolNamespace>,
    /// Exact target contribution when established.
    pub target_source: Option<&'a rift_core::DeclarationBinding>,
    /// Selected package or runtime release.
    pub target_revision: Option<&'a rift_protocol::revision::Revision>,
    /// File module interpretation established by the resolution batch.
    pub file_module: FileModuleUse,
}

impl StaticUse<'_> {
    /// Whether this reference waits for checked ECMAScript package projection.
    #[must_use]
    pub const fn is_file_module_reference(&self) -> bool {
        !matches!(self.file_module, FileModuleUse::None)
    }

    /// A checked import at the written module specifier.
    #[must_use]
    pub const fn is_written_module_specifier(&self) -> bool {
        matches!(self.file_module, FileModuleUse::Specifier)
    }

    /// A `CommonJS` load in an exported binding.
    #[must_use]
    pub const fn is_deferred_commonjs_export_import(&self) -> bool {
        matches!(self.file_module, FileModuleUse::CommonJsExportImport)
    }

    /// A local selector checked independently in an incomplete declaration file.
    #[must_use]
    pub const fn is_incomplete_local_export_reference(&self) -> bool {
        matches!(self.file_module, FileModuleUse::IncompleteLocalExport)
    }

    /// A reference at a checked export selector naming an imported declaration.
    #[must_use]
    pub const fn is_imported_export_selector(&self) -> bool {
        matches!(self.file_module, FileModuleUse::ImportedExportSelector)
    }

    /// A written qualifier in a checked relative inline TypeScript import type.
    #[must_use]
    pub const fn is_inline_import_type_reference(&self) -> bool {
        matches!(self.file_module, FileModuleUse::InlineImportType)
    }

    /// The module specifier in a checked relative inline TypeScript import type.
    #[must_use]
    pub const fn is_inline_import_module(&self) -> bool {
        matches!(self.file_module, FileModuleUse::InlineImportModule)
    }

    /// A checked literal load used as a direct call argument.
    #[must_use]
    pub const fn is_commonjs_argument_import(&self) -> bool {
        matches!(self.file_module, FileModuleUse::CommonJsArgumentImport)
    }
}

/// One build's captured semantics and documents not included in publication.
#[derive(Debug)]
pub struct BuiltSemantics {
    /// The graph built over the documents that fit.
    pub semantics: WorkspaceSemantics,
    /// Documents whose Contribution the publication refused.
    pub refused_contributions: Vec<(ProjectPath, RiftError)>,
}

/// An admitted syntax publication awaiting graph construction.
#[derive(Debug)]
#[must_use]
pub struct PreparedSemantics {
    publications: Arc<PublicationSet>,
    modules:
        std::collections::BTreeMap<rift_core::SourceUnitId, rift_protocol::identity::SymbolAddress>,
    revision: u64,
    previous_static: Option<Arc<StaticReplay>>,
    previous_usages: Option<UsageOrders>,
    definition_reuse: Option<owners::DefinitionReuse>,
    /// Documents whose contributions were refused.
    pub refused_contributions: Vec<(ProjectPath, RiftError)>,
}

impl PreparedSemantics {
    /// Builds the graph after the caller has handled omitted documents.
    ///
    /// # Errors
    /// Returns a typed error when graph validation fails.
    pub fn build(self, previous: Option<&NormalizedGraph>) -> Result<BuiltSemantics, RiftError> {
        self.build_with_external(previous, None, None, None, None)
    }

    fn build_with_external(
        self,
        previous: Option<&NormalizedGraph>,
        external: Option<&ExternalTarget<'_>>,
        static_inputs: Option<StaticInputs<'_, '_>>,
        rust_target: Option<&'static str>,
        artifacts: Option<&StaticReplaySource<'_>>,
    ) -> Result<BuiltSemantics, RiftError> {
        let index_revision = IndexRevision::new(self.revision)?;
        let source_revision = SourceRevision::new(self.revision)?;
        let tree_revision = TreeRevision::new(self.revision)?;
        let graph =
            rift_tracing::traced!(component = "analysis", operation = "analysis.normalize", {
                match external {
                    Some(external) => Normalizer::normalize_with(
                        index_revision,
                        source_revision,
                        tree_revision,
                        &self.publications,
                        external,
                    ),
                    None => Normalizer::normalize(
                        index_revision,
                        source_revision,
                        tree_revision,
                        &self.publications,
                        previous,
                    ),
                }
            })?;
        let syntax_provider = ProviderId::new(SYNTAX_PROVIDER_ID)?;
        let definitions = Arc::new(
            self.definition_reuse
                .as_ref()
                .and_then(|input| owners::UnitDefinitions::reuse(&graph, input))
                .unwrap_or_else(|| owners::UnitDefinitions::build(&graph)),
        );
        drop(self.definition_reuse);
        let static_resolution =
            crate::ResolutionBudget::current().checked(|| match static_inputs {
                Some((sources, shared, input)) if self.refused_contributions.is_empty() => {
                    rift_tracing::traced!(
                        component = "analysis",
                        operation = "analysis.static_resolution",
                        {
                            let previous = self.previous_static.as_deref();
                            match artifacts {
                                Some(artifacts) => {
                                    crate::static_resolution::resolve_reusing_with_artifacts(
                                        &graph, sources, shared, input, previous, artifacts,
                                    )
                                }
                                None => crate::static_resolution::resolve_reusing(
                                    &graph, sources, shared, input, previous,
                                ),
                            }
                        }
                    )
                }
                _ => StaticResolution::default(),
            })?;
        if static_resolution.cancelled {
            return rift_error::errors::index::workspace_cancelled().fail();
        }
        let mut modules = definitions.edge_modules.clone();
        modules.extend(self.modules);
        let mut semantics = WorkspaceSemantics {
            graph,
            modules,
            syntax_provider,
            rust_target,
            static_resolution: StaticResolution::default(),
            static_occurrence_order: Arc::default(),
            external_occurrence_order: Arc::default(),
            static_use_files: Arc::default(),
            static_call_gaps: std::sync::OnceLock::new(),
            static_use_file_counts: std::sync::OnceLock::new(),
            use_units: std::sync::OnceLock::new(),
            use_preparation: UsePreparation::default(),
            file_users: std::sync::OnceLock::new(),
            outside_modules: std::collections::BTreeSet::new(),
            rust_crates: std::collections::BTreeMap::new(),
            apart: captured::RowsApart::default(),
            binding_dependents: Arc::default(),
            captured_sources: captured::AdmittedSources::default(),
            typescript_resolution: Arc::default(),
            cargo_manifests: Arc::default(),
            rust_module_cache: None,
            typescript_module_cache: None,
            python_module_cache: None,
            placed_tree: None,
            placed_context: None,
            #[cfg(test)]
            placed_files: 0,
            definitions,
            answered: None,
        };
        semantics.hold_static_resolution(static_resolution, self.previous_usages.as_ref());
        Ok(BuiltSemantics {
            semantics,
            refused_contributions: self.refused_contributions,
        })
    }
}

type ExternalOrder =
    Arc<crate::static_resolution::UsageOrder<crate::static_resolution::ExternalOccurrence>>;

/// The usages of one publication by the declaration they name: one of the workspace, and one
/// of a package or runtime.
#[derive(Debug)]
pub(crate) struct UsageOrders {
    internal: Arc<crate::static_resolution::UsageOrder>,
    external: ExternalOrder,
    lengths: (usize, usize),
    boundaries: crate::static_resolution::BatchBoundaries,
    files: Arc<FileRuns>,
}

type FileRuns =
    std::sync::OnceLock<std::collections::BTreeMap<rift_core::SourceUnitId, Vec<UseRun>>>;

type ExternalTarget<'input> = dyn Fn(&rift_core::ContributionReference) -> Option<rift_protocol::identity::SymbolAddress>
    + 'input;
type StaticInputs<'call, 'source> = (
    &'call [StaticSource<'source>],
    &'call [StaticSource<'source>],
    &'call crate::ModulePlacementInput<'source>,
);

fn selected_rust_target((sources, shared, input): StaticInputs<'_, '_>) -> Option<&'static str> {
    let target = input.rust_target()?;
    let rust = if input.namespace().is_local() {
        sources
            .iter()
            .chain(shared)
            .any(|source| source.language() == Some(ShippedLanguage::Rust))
    } else {
        ShippedLanguage::of(input.language()) == Some(ShippedLanguage::Rust)
    };
    rust.then_some(target.triple())
}

impl StaticResolution {
    fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (external, tracker) = self.external.retained_size(
            tracker,
            crate::static_resolution::ExternalOccurrence::retained_heap,
        );
        let (rows, tracker) = self
            .occurrences
            .retained_size(tracker, StaticOccurrence::retained_heap);
        let (coverage, tracker) =
            rift_protocol::retained_map_material(&self.edge_calls, tracker, |coverage, tracker| {
                let (language, tracker) =
                    get_size2::GetSize::get_heap_size_with_tracker(&coverage.language, tracker);
                (
                    language
                        .saturating_add(
                            coverage
                                .unresolved
                                .capacity()
                                .saturating_mul(std::mem::size_of::<rift_syntax::ByteRange>()),
                        )
                        .saturating_add(rift_protocol::btree_material_bytes::<
                            rift_protocol::read::EdgeKind,
                            u64,
                        >(coverage.omitted.len())),
                    tracker,
                )
            });
        let (patterns, tracker) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.rust_pattern_locals, tracker);
        let (replay, tracker) = match &self.replay {
            Some(replay) => {
                rift_protocol::retained_arc_material(replay, tracker, StaticReplay::retained_size)
            }
            None => (0, tracker),
        };
        (
            external
                .saturating_add(rows)
                .saturating_add(coverage)
                .saturating_add(patterns)
                .saturating_add(replay),
            tracker,
        )
    }
}

impl WorkspaceSemantics {
    /// Whether a lookup ran out of memory and needs another pass.
    #[must_use]
    pub const fn has_limited_lookups(&self) -> bool {
        self.static_resolution.limited
    }

    pub(crate) const fn has_limited_rust_lookups(&self) -> bool {
        self.static_resolution.rust_limited
    }

    pub(crate) fn note_limited_exports(&mut self) {
        self.static_resolution.note_limited_rust();
    }

    /// Returns the shared resolver context and this path's encoded static replay facts.
    #[must_use]
    pub fn static_replay_artifact(
        &self,
        path: &rift_core::ProjectPath,
    ) -> Option<crate::StaticReplayArtifact> {
        self.static_resolution
            .replay
            .as_ref()?
            .encode_path(path, Some(&self.graph))
    }

    /// Encodes the replay facts of an edited file with the unit stamps of
    /// the base that established its declaration claims.
    #[must_use]
    pub fn overlay_replay_artifact(
        &self,
        path: &rift_core::ProjectPath,
        base: &Self,
    ) -> Option<crate::StaticReplayArtifact> {
        let replay = self.static_resolution.replay.as_ref()?;
        if !replay.lies_over(base.graph.publications()) {
            return None;
        }
        replay.encode_with_units(
            path,
            base.static_resolution.replay.as_ref()?,
            Some(&base.graph),
        )
    }

    /// The files an overlay of this publication must resolve again for `changed`: the
    /// changed, added and deleted files, the files `placed` names because the delta changes
    /// their module placement, the files whose recorded static pass read one of them, and
    /// the files that state a use of one of their declarations.
    ///
    /// Not every pass is recorded, so another file can answer otherwise too: the overlay
    /// finds those with [`Self::files_stating_other_uses`] once its tree is resolved.
    ///
    /// A `root` among the changed files, a crate root, a module file or a manifest, is read
    /// by every file it places, and a pass records the read for each: it names only the
    /// files that state a use of one of its declarations. The `referring` files name a moved
    /// module or a dependency, which no pass of this publication read.
    #[must_use]
    #[rift_tracing::timed("analysis.invalidated_files", component = "analysis")]
    pub fn invalidated_by(
        &self,
        changed: &std::collections::BTreeSet<rift_core::ProjectPath>,
        roots: &std::collections::BTreeSet<rift_core::ProjectPath>,
        placed: &std::collections::BTreeSet<rift_core::ProjectPath>,
        referring: &std::collections::BTreeSet<rift_core::ProjectPath>,
    ) -> std::collections::BTreeSet<rift_core::ProjectPath> {
        let mut invalidated = changed.clone();
        invalidated.extend(placed.iter().cloned());
        let named = invalidated
            .iter()
            .filter(|path| !roots.contains(*path) || placed.contains(*path))
            .map(rift_core::ProjectPath::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        let mut readers = Vec::new();
        if let Some(replay) = self.static_resolution.replay.as_deref() {
            readers.extend(replay.readers_of(&named).cloned());
        }
        let declaring = invalidated
            .iter()
            .chain(roots)
            .map(rift_core::ProjectPath::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        readers.extend(
            self.users_of(&declaring)
                .into_iter()
                .filter_map(|path| rift_core::ProjectPath::new(path).ok()),
        );
        invalidated.extend(readers);
        invalidated.extend(referring.iter().cloned());
        invalidated
    }

    /// The files that state a use whose target this publication declares in one of `paths`.
    fn users_of(
        &self,
        paths: &std::collections::BTreeSet<&str>,
    ) -> std::collections::BTreeSet<&str> {
        if paths.is_empty() {
            return std::collections::BTreeSet::new();
        }
        let users = self.file_users();
        paths.iter().flat_map(|path| users.of_file(path)).collect()
    }

    /// Builds what the first edit over this publication asks for: the users of every file, and
    /// the places of the uses each file states, which [`Self::files_stating_other_uses`]
    /// compares. Each reads every row once and is held, so the edit reads those of the files it
    /// answers for alone. The counts of the uses are left out: they take many times longer, and
    /// no build of an edit asks for them.
    pub fn prepare_edits(&self) {
        let _ = self.file_users();
        let _ = self.static_use_files();
    }

    /// Whether everything [`Self::prepare_edits`] builds is held.
    #[must_use]
    pub fn edits_prepared(&self) -> bool {
        self.file_users.get().is_some() && self.static_use_files.get().is_some()
    }

    /// Whether the count of the uses each file states is held, which
    /// [`Self::static_use_count`] makes.
    #[must_use]
    pub fn counts_prepared(&self) -> bool {
        self.static_use_file_counts.get().is_some()
    }

    /// The users of every project file. It reads every row of this publication once and is
    /// held with it: the edits over one base ask the same publication.
    fn file_users(&self) -> &use_units::FileUsers {
        self.file_users.get_or_init(|| {
            rift_tracing::traced!(component = "analysis", operation = "analysis.file_users", {
                use_units::FileUsers::of(
                    self.static_resolution
                        .occurrences
                        .iter()
                        .filter(|row| row.edge_kind.is_none() || row.edge_from.is_some())
                        .filter_map(|row| {
                            let target = row.target_binding.as_ref()?.unit();
                            (target.resolver().as_str() == "project")
                                .then(|| (row.binding.unit().key().as_str(), target.key().as_str()))
                        }),
                )
            })
        })
    }

    /// The project files this publication resolved whose static rows are not those `base`
    /// states: an overlay answers for them, and every other file reads from `base`.
    ///
    /// `base` is the publication this one was built after. The files left to it are
    /// not compared: the recorded passes of both are the same, and so are their rows, but
    /// for the place of a declaration that moved.
    #[must_use]
    #[rift_tracing::timed("analysis.files_stating_other_uses", component = "analysis")]
    pub fn files_stating_other_uses(
        &self,
        base: &Self,
    ) -> std::collections::BTreeSet<rift_core::ProjectPath> {
        let left = &self.static_resolution.left_to_base;
        let carried = &self.static_resolution.from_overlay;
        let own = self.static_use_files();
        // Most files are left to the base, so none of them gets a path of its own here.
        let gone = base
            .static_use_files()
            .keys()
            .filter(|unit| !left.contains(unit.key().as_str()) && !own.contains_key(*unit));
        own.keys()
            .chain(gone)
            .filter(|unit| {
                unit.resolver().as_str() == "project"
                    && !left.contains(unit.key().as_str())
                    && !carried.contains(unit.key().as_str())
            })
            .filter(|unit| {
                !same_rows(self.internal_rows(unit), base.internal_rows(unit))
                    || !same_rows(self.external_rows(unit), base.external_rows(unit))
            })
            .filter_map(|unit| rift_core::ProjectPath::new(unit.key().as_str()).ok())
            .chain(self.static_resolution.placed_again.iter().cloned())
            .chain(carried.iter().cloned())
            .collect()
    }

    /// The files this overlay answers for, including those with no occurrences.
    pub(crate) fn overlay_answers(&self) -> Option<&std::collections::BTreeSet<String>> {
        self.answered.as_deref()
    }

    /// Restore the earlier overlay's part of a selection whose inputs are unchanged.
    /// Every other file in the selection still reads its rows from the same base.
    pub(crate) fn restate_overlay_rows<'a>(
        &self,
        resolution: &mut StaticResolution,
        paths: impl Iterator<Item = &'a rift_core::ProjectPath>,
    ) {
        let Some(answered) = self.overlay_answers() else {
            return;
        };
        let units = paths
            .filter(|path| answered.contains(path.as_str()))
            .filter_map(|path| {
                let unit = rift_core::SourceUnitId::for_project(path).ok()?;
                let path = resolution.left_to_base.take(path)?;
                resolution.from_overlay.insert(path);
                Some(unit)
            })
            .collect::<Vec<_>>();
        // The replacements refer to the base, not to the previous overlay.
        let places = std::mem::take(&mut resolution.places);
        self.restate_rows(resolution, &units);
        resolution.places = places;
    }

    /// Merge the finished batches and call coverage of these files in their original order.
    fn restate_rows(&self, resolution: &mut StaticResolution, units: &[rift_core::SourceUnitId]) {
        if units.is_empty() {
            return;
        }
        let rows = |external| {
            let rows = units.iter().flat_map(|unit| self.use_rows(unit, external));
            rows.collect::<Vec<_>>()
        };
        let (internal, external) = (rows(false), rows(true));
        resolution.state_rows_of(&self.static_resolution, units, (&internal, &external));
    }

    /// Whether every row this publication states of the file `unit` can be taken over with
    /// the present `places` of what it names.
    pub(crate) fn states_placed(
        &self,
        unit: &rift_core::SourceUnitId,
        places: &crate::static_resolution::Places,
    ) -> bool {
        let resolution = &self.static_resolution;
        self.use_rows(unit, false)
            .flat_map(|rows| resolution.occurrences.range(rows).iter())
            .all(|row| places.places(row))
            && self
                .use_rows(unit, true)
                .flat_map(|rows| resolution.external.range(rows).iter())
                .filter_map(|row| row.target_binding.as_ref())
                .all(|binding| !places.covers(binding.unit()))
    }

    /// The static rows of one file with the file module interpretation of their batch.
    fn internal_rows<'a>(
        &'a self,
        unit: &rift_core::SourceUnitId,
    ) -> impl Iterator<Item = (FileModuleUse, &'a StaticOccurrence)> + use<'a> {
        self.use_runs(unit)
            .iter()
            .filter(|run| !run.external)
            .flat_map(move |run| {
                let rows = self.static_resolution.occurrences.range(run.rows.clone());
                rows.iter().map(move |row| (run.mode, row))
            })
    }

    /// The external rows of one file with the file module interpretation of their batch.
    fn external_rows<'a>(
        &'a self,
        unit: &rift_core::SourceUnitId,
    ) -> impl Iterator<
        Item = (
            FileModuleUse,
            &'a crate::static_resolution::ExternalOccurrence,
        ),
    > + use<'a> {
        self.use_runs(unit)
            .iter()
            .filter(|run| run.external)
            .flat_map(move |run| {
                let rows = self.static_resolution.external.range(run.rows.clone());
                rows.iter().map(move |row| (run.mode, row))
            })
    }

    fn use_runs(&self, unit: &rift_core::SourceUnitId) -> &[UseRun] {
        self.static_use_files()
            .get(unit)
            .map_or(&[][..], Vec::as_slice)
    }

    /// The positions of the static rows one file states, or of its `external` ones, run by
    /// run. The runs of one batch are in row order.
    fn use_rows<'a>(
        &'a self,
        unit: &rift_core::SourceUnitId,
        external: bool,
    ) -> impl Iterator<Item = std::ops::Range<usize>> + use<'a> {
        let runs = self.use_runs(unit).iter();
        runs.filter(move |run| run.external == external)
            .map(|run| run.rows.clone())
    }

    /// The files and manifests that declare one of `paths` as a module: the manifest of its
    /// package and every source file that names it. The declarations are read once for all
    /// of `paths`.
    pub fn declared_by(
        &self,
        paths: &std::collections::BTreeSet<&str>,
    ) -> impl Iterator<Item = &str> {
        self.binding_dependents
            .iter()
            .filter(move |(_, declared)| {
                if paths.len() < declared.len() {
                    paths.iter().any(|path| declared.contains(*path))
                } else {
                    declared.iter().any(|path| paths.contains(path.as_str()))
                }
            })
            .map(|(declaring, _)| declaring.as_str())
    }

    /// The files of `paths` and every module file below them: the files each declares, and
    /// the files those declare in turn. A file below several of them is read once.
    #[must_use]
    pub fn module_subtrees<'a>(
        &'a self,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> std::collections::BTreeSet<&'a str> {
        let mut pending = paths.into_iter().collect::<Vec<_>>();
        let mut subtrees = pending
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        while let Some(declaring) = pending.pop() {
            for declared in self.binding_dependents(declaring) {
                if subtrees.insert(declared) {
                    pending.push(declared);
                }
            }
        }
        subtrees
    }

    /// The files that state a use this publication left without a target: a reference that
    /// names something not declared yet is the reverse edge of a module or dependency
    /// that does not exist here.
    pub fn files_with_unresolved_uses(&self) -> impl Iterator<Item = &str> {
        self.static_resolution
            .edge_calls
            .iter()
            .filter(|(unit, coverage)| {
                unit.resolver().as_str() == "project"
                    && (coverage.unavailable || !coverage.unresolved.is_empty())
            })
            .map(|(unit, _)| unit.key().as_str())
    }

    /// The recorded passes a later build of this tree takes over.
    pub(crate) fn static_replay(&self) -> Option<&StaticReplay> {
        self.static_resolution.replay.as_deref()
    }

    /// Whether this publication and `other` hold the same recorded pass of the file at
    /// `path`: the build of one took it from the other instead of resolving the file again.
    #[must_use]
    pub fn shares_static_pass_with(&self, other: &Self, path: &rift_core::ProjectPath) -> bool {
        self.static_replay()
            .zip(other.static_replay())
            .is_some_and(|(mine, theirs)| mine.holds_primary_of(theirs, path))
    }

    /// Whether this publication holds a process-local cache for static resolution.
    #[must_use]
    pub fn holds_static_replay(&self) -> bool {
        self.static_resolution.replay.is_some()
    }

    /// Whether static capture establishes every call edge in the selected source range.
    ///
    /// Incoming reads require every captured source of the same language, across its dialects.
    /// JavaScript and TypeScript share incoming coverage because their imports can cross languages.
    /// Parse errors, unresolved calls, and missing identities prevent completeness.
    #[must_use]
    pub fn static_call_evidence_complete(
        &self,
        unit: &rift_core::SourceUnitId,
        range: Option<rift_syntax::ByteRange>,
    ) -> bool {
        let Some(range) = range else {
            return self
                .static_call_coverage(unit)
                .is_some_and(|(language, _)| self.static_call_gaps(language) == 0);
        };
        self.static_resolution
            .edge_calls
            .get(unit)
            .is_some_and(|selected| {
                !selected.unavailable
                    && !selected
                        .unresolved
                        .iter()
                        .any(|site| range.encloses(*site) || site.encloses(range))
            })
    }

    /// The language whose files can call a declaration of `language`: its dialects are one
    /// language, and so are JavaScript and TypeScript.
    #[must_use]
    pub fn caller_language(language: &rift_protocol::read::Language) -> Option<ShippedLanguage> {
        match ShippedLanguage::of(language)?.without_dialect() {
            ShippedLanguage::JavaScript => Some(ShippedLanguage::TypeScript),
            language => Some(language),
        }
    }

    /// The caller language of one captured file, and whether every call it states has a
    /// target.
    #[must_use]
    pub fn static_call_coverage(
        &self,
        unit: &rift_core::SourceUnitId,
    ) -> Option<(ShippedLanguage, bool)> {
        let coverage = self.static_resolution.edge_calls.get(unit)?;
        let complete = !coverage.unavailable && coverage.unresolved.is_empty();
        Some((Self::caller_language(&coverage.language)?, complete))
    }

    /// How many captured files of the caller language `language` state a call without a
    /// target.
    #[must_use]
    pub fn static_call_gaps(&self, language: ShippedLanguage) -> usize {
        self.static_call_gaps
            .get_or_init(|| {
                let mut gaps = std::collections::BTreeMap::<ShippedLanguage, usize>::new();
                for unit in self.static_resolution.edge_calls.keys() {
                    if let Some((language, false)) = self.static_call_coverage(unit) {
                        let count = gaps.entry(language).or_default();
                        *count = count.saturating_add(1);
                    }
                }
                gaps
            })
            .get(&language)
            .copied()
            .unwrap_or_default()
    }

    /// Builds one syntax publication and one normalized graph over one file set.
    ///
    /// Every document takes the project placement, [`DocumentPlacement::project`];
    /// the build itself is [`Self::build_placed`].
    ///
    /// # Errors
    ///
    /// Returns a typed error when publication or graph validation fails.
    pub fn build<'a>(
        documents: impl IntoIterator<Item = &'a SyntaxDocument>,
        revision: u64,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        let placed = documents
            .into_iter()
            .map(|document| {
                Ok(PlacedDocument {
                    document,
                    placement: DocumentPlacement::project(document)?,
                })
            })
            .collect::<Result<Vec<_>, RiftError>>()?;
        Self::build_placed(&placed, revision, previous)
    }

    /// Builds the publication and one normalized graph over documents the caller placed.
    ///
    /// A document whose declarations the syntax publication refuses for any other reason
    /// names itself in the error, so the index can leave that one file out instead.
    ///
    /// # Errors
    ///
    /// Returns a typed error when publication or graph validation fails.
    pub fn build_placed(
        documents: &[PlacedDocument<'_>],
        revision: u64,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        let facts = documents
            .iter()
            .map(|placed| PlacedFacts {
                facts: placed.document.facts(),
                path: placed.document.path(),
                placement: placed.placement.clone(),
            })
            .collect::<Vec<_>>();
        Self::build_facts_placed(&facts, revision, previous)
    }

    /// Builds one project publication from path-independent syntax facts.
    /// Contribution refusals are returned by path so the workspace index can leave all
    /// refused files out in one build pass.
    ///
    /// # Errors
    ///
    /// Returns a typed error when one source path, publication, or graph is invalid.
    pub fn build_project_facts<'a>(
        documents: impl IntoIterator<Item = (&'a SyntaxFacts, &'a ProjectPath)>,
        revision: u64,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        Self::prepare_project_facts(documents, revision)?.build(previous)
    }

    /// Admits project declarations before graph construction.
    ///
    /// # Errors
    /// Returns a typed error when source placement or publication validation fails.
    pub fn prepare_project_facts<'a>(
        documents: impl IntoIterator<Item = (&'a SyntaxFacts, &'a ProjectPath)>,
        revision: u64,
    ) -> Result<PreparedSemantics, RiftError> {
        let placed = documents
            .into_iter()
            .map(|(facts, path)| {
                Ok(PlacedFacts {
                    facts,
                    path,
                    placement: DocumentPlacement::project_path(path)?,
                })
            })
            .collect::<Result<Vec<_>, RiftError>>()?;
        Self::prepare_facts_placed(&placed, revision, true)
    }

    /// Builds one publication and graph over compact syntax facts with explicit source paths.
    ///
    /// # Errors
    ///
    /// Returns a typed error when publication or graph validation fails.
    pub fn build_facts_placed(
        documents: &[PlacedFacts<'_>],
        revision: u64,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        Self::prepare_facts_placed(documents, revision, false)?.build(previous)
    }

    pub(crate) fn build_facts_placed_with_external(
        documents: &[PlacedFacts<'_>],
        revision: u64,
        external: &ExternalTarget<'_>,
        static_inputs: StaticInputs<'_, '_>,
    ) -> Result<BuiltSemantics, RiftError> {
        let ordinary = documents.len().saturating_sub(static_inputs.1.len());
        Self::prepare_facts_with(
            documents,
            revision,
            false,
            None,
            |index, placed, builder| {
                if index >= ordinary {
                    return builder.add_facts_placed(placed.facts, &placed.placement);
                }
                builder.add_facts_placed_with_bindings(placed.facts, &placed.placement, true)
            },
        )?
        .build_with_external(
            None,
            Some(external),
            Some(static_inputs),
            selected_rust_target(static_inputs),
            None,
        )
    }

    fn prepare_facts_placed(
        documents: &[PlacedFacts<'_>],
        revision: u64,
        collect_refused_contributions: bool,
    ) -> Result<PreparedSemantics, RiftError> {
        Self::prepare_facts_with(
            documents,
            revision,
            collect_refused_contributions,
            None,
            |_, placed, builder| builder.add_facts_placed(placed.facts, &placed.placement),
        )
    }

    fn prepare_facts_with(
        documents: &[PlacedFacts<'_>],
        revision: u64,
        collect_refused_contributions: bool,
        held: Option<&rift_provider::ProviderPublication>,
        mut add: impl FnMut(
            usize,
            &PlacedFacts<'_>,
            &mut SyntaxPublicationBuilder,
        ) -> Result<(), RiftError>,
    ) -> Result<PreparedSemantics, RiftError> {
        let source_revision = SourceRevision::new(revision)?;
        let tree_revision = TreeRevision::new(revision)?;
        let provider_revision = ProviderRevision::new(revision)?;
        let mut builder =
            SyntaxPublicationBuilder::new(provider_revision, source_revision, tree_revision)?;
        let mut refused_contributions = Vec::new();
        for (offered, placed) in documents.iter().enumerate() {
            match add(offered, placed, &mut builder) {
                Ok(()) => {}
                Err(error)
                    if collect_refused_contributions
                        && error.slug().as_str().starts_with("rift.core.contribution_") =>
                {
                    let error = error.with(ErrorContext::new(
                        "path",
                        ErrorValue::path(placed.path.as_str()),
                    ));
                    refused_contributions.push((placed.path.clone(), error));
                }
                Err(error) => {
                    return error
                        .with(ErrorContext::new(
                            "path",
                            ErrorValue::path(placed.path.as_str()),
                        ))
                        .fail();
                }
            }
        }
        let publication = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.validate_publication",
            {
                match held {
                    Some(held) => builder.build_reusing(held),
                    None => builder.build(),
                }
            }
        )?;
        let publications = Arc::new(PublicationSet::empty().replaced(publication));
        let modules = documents
            .iter()
            .filter_map(|document| {
                let placement = &document.placement;
                Some((placement.unit().clone(), placement.module()?.clone()))
            })
            .collect();
        Ok(PreparedSemantics {
            previous_static: None,
            previous_usages: None,
            definition_reuse: None,
            publications,
            modules,
            revision,
            refused_contributions,
        })
    }

    /// Returns captured normalized graph.
    #[must_use]
    pub const fn graph(&self) -> &NormalizedGraph {
        &self.graph
    }

    /// The files of the tree this publication's documents are a part of whose declarations
    /// its base does not hold as this tree has them: another module, another address of an
    /// implementation, or other declarations a macro makes. The changed files are among
    /// them, and so is a file no edit touched that implements or expands what a changed one
    /// declares. Empty for a publication of a whole tree.
    #[must_use]
    pub const fn placed_apart(&self) -> &std::collections::BTreeSet<rift_core::ProjectPath> {
        &self.apart.placed
    }

    /// The files of that tree that declare what the base holds and publish other names of
    /// other files: a file no edit touched that exports the names of a changed one.
    #[must_use]
    pub const fn published_apart(&self) -> &std::collections::BTreeSet<rift_core::ProjectPath> {
        &self.apart.published
    }

    /// Whether no namespace reaches `unit` by construction, so its declarations carry no
    /// identity because the language assigns none there, not because analysis failed.
    ///
    /// A Rust binary, example, integration test, benchmark, or build script, and the
    /// modules it declares, sits outside every library namespace. Files no Cargo target
    /// reaches also sit outside every library namespace when the library traversal
    /// rules out hidden module sources.
    #[must_use]
    pub fn outside_modules(&self, unit: &rift_core::SourceUnitId) -> bool {
        self.outside_modules.contains(unit)
    }

    /// Physical sources whose module placement depends on the selected source.
    pub fn binding_dependents(&self, path: &str) -> impl Iterator<Item = &str> {
        self.binding_dependents
            .get(path)
            .into_iter()
            .flatten()
            .map(String::as_str)
    }

    /// The crate whose coverage the Rust `unit` counts toward, if one does: the crate whose
    /// library namespace alone reaches it, or for a file no library reaches, the library of
    /// the innermost package that contains it.
    #[must_use]
    pub fn crate_of(&self, unit: &rift_core::SourceUnitId) -> Option<&str> {
        self.rust_crates.get(unit).map(String::as_str)
    }

    /// The target triple used to resolve conditional Rust items in this publication.
    /// Absent when the analysis selected no target or did not analyze Rust.
    #[must_use]
    pub const fn rust_target(&self) -> Option<&'static str> {
        self.rust_target
    }

    /// Whether a package or registry dependency already names this crate.
    #[must_use]
    pub fn knows_rust_crate(&self, name: &str) -> bool {
        self.cargo_manifests.knows_crate(name)
    }

    /// Syntax errors in this publication, with the line and whether the name is unknown.
    pub fn rust_manifest_errors(&self) -> impl Iterator<Item = (&ProjectPath, usize, bool)> {
        self.cargo_manifests.errors()
    }

    pub(crate) fn unit_module(
        &self,
        unit: &rift_core::SourceUnitId,
    ) -> Option<&rift_protocol::identity::SymbolAddress> {
        self.modules.get(unit)
    }

    pub(crate) fn use_owner<'a>(
        &'a self,
        used: &StaticUse<'a>,
    ) -> Option<&'a rift_protocol::identity::SymbolAddress> {
        used.owner
            .or_else(|| self.definitions.enclosing_owner(used.source))
            .or_else(|| self.unit_module(used.source.unit()))
    }

    pub(crate) fn hold_static_resolution(
        &mut self,
        resolution: StaticResolution,
        previous: Option<&UsageOrders>,
    ) {
        use crate::static_resolution::UsageOrder;
        // An overlay first chooses the files it answers for. Sorting the whole
        // tree here and the retained rows again in answering does no useful
        // work for a comparison, which reads by file.
        if resolution
            .replay
            .as_ref()
            .is_some_and(|replay| replay.is_overlaid())
        {
            self.static_occurrence_order = Arc::default();
            self.external_occurrence_order = Arc::default();
            self.static_resolution = resolution;
            self.forget_occurrence_files();
            return;
        }
        let external = previous.map(|held| &held.external);
        let internal = previous.map(|held| &held.internal);
        self.static_occurrence_order = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_usage_index",
            { UsageOrder::build(&resolution.occurrences, internal) }
        );
        self.external_occurrence_order = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.external_usage_index",
            { UsageOrder::build(&resolution.external, external) }
        );
        self.static_resolution = resolution;
        self.forget_occurrence_files();
        // UsageOrder shares its allocation only when all row chunks match.
        // Equal batch boundaries then put every file run at the same offsets.
        if let Some(held) = previous
            && (self.static_resolution.occurrences.is_empty()
                || Arc::ptr_eq(&held.internal, &self.static_occurrence_order))
            && (self.static_resolution.external.is_empty()
                || Arc::ptr_eq(&held.external, &self.external_occurrence_order))
            && held.lengths
                == (
                    self.static_resolution.occurrences.len(),
                    self.static_resolution.external.len(),
                )
            && held.boundaries == self.static_resolution.batch_boundaries()
        {
            self.static_use_files = Arc::clone(&held.files);
        }
    }

    fn forget_occurrence_files(&mut self) {
        self.static_use_files = Arc::default();
        self.static_call_gaps = std::sync::OnceLock::new();
        self.static_use_file_counts = std::sync::OnceLock::new();
        self.use_units = std::sync::OnceLock::new();
        self.file_users = std::sync::OnceLock::new();
    }

    /// Leaves the static pass to a later publication of the same sources: this one holds
    /// no static occurrence and reports unavailable call coverage for every unit.
    pub(crate) fn defer_static_resolution(&mut self, sources: &[StaticSource<'_>]) {
        self.static_resolution = crate::static_resolution::deferred(sources);
        self.static_occurrence_order = Arc::default();
        self.external_occurrence_order = Arc::default();
        self.forget_occurrence_files();
    }

    /// Whether semantic resolution classified a syntactic local as a constant pattern.
    pub(crate) fn rust_pattern_local(
        &self,
        identity: &rift_protocol::identity::SymbolAddress,
    ) -> bool {
        self.static_resolution
            .rust_pattern_locals
            .contains(identity)
    }

    pub(crate) fn static_occurrences(&self) -> impl Iterator<Item = &StaticOccurrence> {
        self.static_resolution
            .occurrences
            .iter()
            .filter(|row| row.is_usage())
    }

    fn usages_at(
        &self,
        rows: std::ops::Range<usize>,
    ) -> impl Iterator<Item = StaticUsage<'_>> + use<'_> {
        self.static_resolution
            .occurrences
            .range(rows)
            .iter()
            .filter(|row| row.is_usage())
            .map(|occurrence| StaticUsage {
                binding: &occurrence.binding,
                range: occurrence.callee_range,
                file_key: occurrence.source_identity.clone(),
                role: occurrence.role,
                target_source: occurrence.target_binding.as_ref(),
                target_owner: None,
                target_revision: None,
            })
    }

    fn external_usages_at(
        &self,
        rows: std::ops::Range<usize>,
    ) -> impl Iterator<Item = StaticUsage<'_>> + use<'_> {
        self.static_resolution
            .external
            .range(rows)
            .iter()
            .map(|occurrence| StaticUsage {
                binding: &occurrence.binding,
                range: occurrence.callee_range,
                file_key: occurrence.source_identity.clone(),
                role: occurrence.role,
                target_source: occurrence.target_binding.as_ref(),
                target_owner: Some(&occurrence.target_owner),
                target_revision: occurrence.target_revision.as_ref(),
            })
    }

    /// The usages one file states, in resolution order: those with a declaration in the
    /// workspace, then those naming a package or runtime declaration. Rows are borrowed
    /// from this publication.
    pub fn file_static_usages(
        &self,
        unit: &rift_core::SourceUnitId,
    ) -> impl Iterator<Item = StaticUsage<'_>> + use<'_> {
        let in_row_order = |external| {
            let mut runs = self.use_rows(unit, external).collect::<Vec<_>>();
            runs.sort_unstable_by_key(|rows| rows.start);
            runs.into_iter()
        };
        let internal = in_row_order(false).flat_map(|rows| self.usages_at(rows));
        let external = in_row_order(true).flat_map(|rows| self.external_usages_at(rows));
        internal.chain(external)
    }

    /// Limits the rows an overlay read takes from this publication to those of `paths`:
    /// the files the overlay answers for. Every other file reads from `base`. One of `paths`
    /// this publication left to the base has the rows `base` states, with the present places
    /// of what they name.
    ///
    /// The publication then holds what that read takes and nothing else: the rows and edges
    /// of those files, the owners of their rows, and no TypeScript or Python module cache,
    /// or record of the rest of the tree. A later build never reads it as its predecessor.
    /// Two things it keeps for a later build of the same overlay. That build takes the
    /// prepared Rust modules of the whole tree through
    /// `ModulePlacementInput::with_module_preparation_of` when every input the preparation
    /// read is as it was. It takes the recorded passes through
    /// `ModulePlacementInput::with_overlaid` over the same base; most of what they hold is
    /// what the base holds.
    #[must_use]
    #[rift_tracing::timed("analysis.answering_files", component = "analysis")]
    pub fn answering(
        mut self,
        paths: &std::collections::BTreeSet<rift_core::ProjectPath>,
        base: &Self,
    ) -> Self {
        let answered: std::collections::BTreeSet<String> =
            paths.iter().map(|path| path.as_str().to_owned()).collect();
        self.graph.retain_edges_only(|edge| {
            edge.occurrence()
                .is_some_and(|source| answered.contains(source.unit().key().as_str()))
        });
        let answers = |unit: &rift_core::SourceUnitId| {
            unit.resolver().as_str() != "project" || answered.contains(unit.key().as_str())
        };
        // files_stating_other_uses has already grouped the rows by file.
        // If every group stays, its batch offsets are still exact.
        let files = self.static_use_files.get();
        let mut resolution = std::mem::take(&mut self.static_resolution);
        resolution.replay = resolution.replay.filter(|replay| replay.is_overlaid());
        let left = std::mem::take(&mut resolution.left_to_base);
        resolution.from_overlay.clear();
        resolution.placed_again = std::collections::BTreeSet::new();
        let keeps_rows = if let Some(files) = files {
            let mut internal = Vec::new();
            let mut external = Vec::new();
            for run in files
                .iter()
                .filter(|(unit, _)| !answers(unit))
                .flat_map(|(_, runs)| runs)
            {
                let omitted = if run.external {
                    &mut external
                } else {
                    &mut internal
                };
                omitted.push(run.rows.clone());
            }
            let unchanged = internal.is_empty() && external.is_empty();
            if !unchanged {
                resolution.omit_runs(internal, external);
            }
            unchanged
        } else {
            resolution.retain_units(answers);
            false
        };
        let left = left
            .intersection(paths)
            .filter_map(|path| rift_core::SourceUnitId::for_project(path).ok())
            .collect::<Vec<_>>();
        base.restate_rows(&mut resolution, &left);
        resolution.places = crate::static_resolution::Places::default();
        if keeps_rows && left.is_empty() {
            self.static_resolution = resolution;
            let files = Arc::clone(&self.static_use_files);
            self.forget_occurrence_files();
            self.static_use_files = files;
        } else {
            self.hold_static_resolution(resolution, None);
        }
        self.typescript_module_cache = None;
        self.python_module_cache = None;
        self.placed_context = None;
        // The uses of a source several crates compile name their owner through its module.
        let mut resolved_modules = std::mem::take(&mut self.captured_sources.resolved_modules);
        resolved_modules.retain(|unit, _| answers(unit));
        self.captured_sources = captured::AdmittedSources::default();
        self.captured_sources.resolved_modules = resolved_modules;
        self.modules.retain(|unit, _| {
            unit.resolver().as_str() != "project" || answered.contains(unit.key().as_str())
        });
        self.answered = Some(Arc::new(answered));
        self
    }

    /// Whether this publication and `other` hold the same prepared Rust modules: a build
    /// of one tree takes them from an earlier build of it instead of preparing them again.
    #[must_use]
    pub fn shares_rust_modules_with(&self, other: &Self) -> bool {
        match (&self.rust_module_cache, &other.rust_module_cache) {
            (Some(mine), Some(theirs)) => mine.shares_preparation(theirs),
            _ => false,
        }
    }

    /// Whether an overlay read takes the rows of `unit` from this publication.
    fn answers(&self, unit: &rift_core::SourceUnitId) -> bool {
        self.answered.as_ref().is_none_or(|paths| {
            unit.resolver().as_str() != "project" || paths.contains(unit.key().as_str())
        })
    }

    /// Whether this publication states a static or external occurrence in `unit`.
    #[must_use]
    pub fn states_occurrences(&self, unit: &rift_core::SourceUnitId) -> bool {
        self.answers(unit) && !self.use_runs(unit).is_empty()
    }

    fn occurrence_units(&self) -> std::collections::BTreeSet<&rift_core::SourceUnitId> {
        self.static_use_files()
            .keys()
            .filter(|unit| self.answers(unit))
            .collect()
    }

    /// The files whose occurrences an overlay read takes, in read order: every file this
    /// publication states an occurrence in, in file order, then each base file this
    /// publication states none in and `hidden` does not name, in file order. `hidden`
    /// answers for the paths the overlay shadows and the base files its changes
    /// invalidate.
    pub fn layered_occurrence_files<'a>(
        &'a self,
        base: &'a Self,
        hidden: &'a dyn Fn(&rift_core::SourceUnitId) -> bool,
    ) -> impl Iterator<Item = (rift_provider::RowLayer, &'a rift_core::SourceUnitId)> {
        use rift_provider::RowLayer;
        let own = self.occurrence_units();
        let mut under = base.occurrence_units();
        under.retain(|unit| !own.contains(unit) && !hidden(unit));
        let own = own.into_iter().map(|unit| (RowLayer::Overlay, unit));
        own.chain(under.into_iter().map(|unit| (RowLayer::Base, unit)))
    }

    /// Usages of this publication read as an overlay over `base`, one file after another
    /// in the order of [`Self::layered_occurrence_files`]: every overlay file comes before
    /// the first base file, and each file's rows keep the order of
    /// [`Self::file_static_usages`]. Base rows are borrowed from `base`.
    pub fn layered_static_usages<'a>(
        &'a self,
        base: &'a Self,
        hidden: &'a dyn Fn(&rift_core::SourceUnitId) -> bool,
    ) -> impl Iterator<Item = (rift_provider::RowLayer, StaticUsage<'a>)> {
        self.layered_occurrence_files(base, hidden)
            .flat_map(move |(layer, unit)| {
                self.layer(base, layer)
                    .file_static_usages(unit)
                    .map(move |usage| (layer, usage))
            })
    }

    const fn layer<'a>(&'a self, base: &'a Self, layer: rift_provider::RowLayer) -> &'a Self {
        match layer {
            rift_provider::RowLayer::Overlay => self,
            rift_provider::RowLayer::Base => base,
        }
    }

    /// Resolved usages of one target read as an overlay over `base`: this publication's,
    /// then the base's from each file this publication states no occurrence in and
    /// `hidden` does not name. Each layer answers from its own order by target.
    pub fn layered_static_usage_evidence<'a>(
        &'a self,
        base: &'a Self,
        hidden: &'a dyn Fn(&rift_core::SourceUnitId) -> bool,
        target: &'a rift_protocol::identity::SymbolAddress,
    ) -> impl Iterator<Item = (rift_provider::RowLayer, StaticUsage<'a>)> {
        use rift_provider::RowLayer;
        let own = self
            .static_usage_evidence(target)
            .filter(|usage| self.answers(usage.binding.unit()))
            .map(|usage| (RowLayer::Overlay, usage));
        let under = base
            .static_usage_evidence(target)
            .filter(move |usage| {
                let unit = usage.binding.unit();
                !self.states_occurrences(unit) && !hidden(unit)
            })
            .map(|usage| (RowLayer::Base, usage));
        own.chain(under)
    }

    /// Runs of static-use rows by the file that states them, each file's runs in
    /// resolution batch order, made on the first read by file.
    fn static_use_files(
        &self,
    ) -> &std::collections::BTreeMap<rift_core::SourceUnitId, Vec<UseRun>> {
        self.static_use_files.get_or_init(|| {
            let mut files = std::collections::BTreeMap::new();
            for (batch, rows) in self.static_resolution.batches().into_iter().enumerate() {
                let run = |external, positions| UseRun {
                    batch,
                    external,
                    rows: positions,
                    mode: if external {
                        FileModuleUse::None
                    } else {
                        rows.mode
                    },
                };
                file_use_runs(
                    &mut files,
                    rows.internal.file_units(|row| row.binding.unit()),
                    rows.internal.positions().start,
                    |rows| run(false, rows),
                );
                file_use_runs(
                    &mut files,
                    rows.external.file_units(|row| row.binding.unit()),
                    rows.external.positions().start,
                    |rows| run(true, rows),
                );
            }
            files
        })
    }

    fn run_uses<'a>(&'a self, run: &'a UseRun) -> impl Iterator<Item = StaticUse<'a>> + use<'a> {
        let resolved_modules = &self.captured_sources.resolved_modules;
        let internal = (!run.external).then(|| {
            self.static_resolution
                .occurrences
                .range(run.rows.clone())
                .iter()
                .filter(|row| row.edge_kind.is_none() || row.edge_from.is_some())
                .map(|row| internal_use(row, run.mode, resolved_modules))
        });
        let external = run.external.then(|| {
            self.static_resolution
                .external
                .range(run.rows.clone())
                .iter()
                .map(move |row| external_use(row, resolved_modules))
        });
        internal
            .into_iter()
            .flatten()
            .chain(external.into_iter().flatten())
    }

    /// The rows one file states with the batch of each, in batch order, repeats included.
    fn batched_uses(
        &self,
        unit: &rift_core::SourceUnitId,
    ) -> impl Iterator<Item = (usize, StaticUse<'_>)> + use<'_> {
        self.use_runs(unit)
            .iter()
            .flat_map(move |run| self.run_uses(run).map(move |row| (run.batch, row)))
    }

    /// Every static use one file states, the repeated rows [`Self::file_static_uses`] drops
    /// included. It compares no row with another one.
    pub fn file_stated_uses(
        &self,
        unit: &rift_core::SourceUnitId,
    ) -> impl Iterator<Item = StaticUse<'_>> + use<'_> {
        self.batched_uses(unit).map(|(_, row)| row)
    }

    /// The static uses one file states, as [`Self::static_uses`] retains them: batch
    /// order, a repeated row kept in its first batch. Rows are borrowed from this
    /// publication. Every file's uses together are the uses of the whole build.
    pub fn file_static_uses(
        &self,
        unit: &rift_core::SourceUnitId,
    ) -> impl Iterator<Item = StaticUse<'_>> + use<'_> {
        self.retained_uses(self.batched_uses(unit))
    }

    /// The uses of [`Self::file_static_uses`] whose expression has one of `ranges`, in its
    /// order. A row repeats only rows of its own range, so no other row is compared.
    pub fn file_static_uses_at(
        &self,
        unit: &rift_core::SourceUnitId,
        ranges: std::collections::BTreeSet<(u64, u64)>,
    ) -> impl Iterator<Item = StaticUse<'_>> + use<'_> {
        self.retained_uses(self.batched_uses(unit).filter(move |(_, row)| {
            let range = row.source.range();
            ranges.contains(&(range.start(), range.end()))
        }))
    }

    /// Static uses of this publication read as an overlay over `base`, one file after
    /// another in the order of [`Self::layered_occurrence_files`]: every overlay file
    /// comes before the first base file, and each file's rows are those of
    /// [`Self::file_static_uses`], complete with target, owner and kind. Base rows are
    /// borrowed from `base`; the layer of a row names the publication that holds its owner.
    pub fn layered_static_uses<'a>(
        &'a self,
        base: &'a Self,
        hidden: &'a dyn Fn(&rift_core::SourceUnitId) -> bool,
    ) -> impl Iterator<Item = (rift_provider::RowLayer, StaticUse<'a>)> {
        self.layered_occurrence_files(base, hidden)
            .flat_map(move |(layer, unit)| {
                self.layer(base, layer)
                    .file_static_uses(unit)
                    .map(move |used| (layer, used))
            })
    }

    /// The files that state the uses of a declaration file, an address or an owner. It reads
    /// every row of this publication once, on the first read, and is held with it. The
    /// resolution of an overlay can hold rows of files it does not answer for: they are left
    /// out, because their base's directory names them.
    pub fn use_units(&self) -> &UseUnits {
        if let Some(units) = self.use_units.get() {
            return units;
        }
        let _building = self.use_preparation.acquire(&|| false);
        self.use_units
            .get_or_init(|| self.collect_use_units(&|| false))
    }

    fn collect_use_units(&self, cancelled: &(dyn Fn() -> bool + Sync)) -> UseUnits {
        rift_tracing::traced!(component = "analysis", operation = "analysis.use_units", {
            let resolved_modules = &self.captured_sources.resolved_modules;
            let uses = self
                .static_resolution
                .batches()
                .into_iter()
                .flat_map(|rows| {
                    let internal = rows
                        .internal
                        .iter()
                        .filter(|row| row.edge_kind.is_none() || row.edge_from.is_some())
                        .map(move |row| internal_use(row, rows.mode, resolved_modules));
                    internal.chain(
                        rows.external
                            .iter()
                            .map(move |row| external_use(row, resolved_modules)),
                    )
                })
                .filter(|row| self.answers(row.source.unit()));
            UseUnits::of(
                uses.take_while(|_| !cancelled()),
                self.graph.edges().iter().take_while(|_| !cancelled()),
            )
        })
    }

    /// Prepares shared use directories once, publishing only whole ones.
    /// Cancellation belongs to the server, so a reader leaving does not discard the build.
    pub fn prepare_uses_cancellable(&self, cancelled: &(dyn Fn() -> bool + Sync)) -> bool {
        let Some(_building) = self.use_preparation.acquire(cancelled) else {
            return false;
        };
        if !self.graph.prepare_edge_files_cancellable(cancelled) {
            return false;
        }
        if self.use_units.get().is_none() {
            let units = self.collect_use_units(cancelled);
            if cancelled() {
                return false;
            }
            let _ = self.use_units.set(units);
        }
        !cancelled()
    }

    /// Builds what the first read of the edges of a symbol asks for: the places of the edges
    /// each file states, and the directory of [`Self::use_units`]. Each reads every row once
    /// and is held.
    pub fn prepare_uses(&self) {
        let _ = self.prepare_uses_cancellable(&|| false);
    }

    /// Whether the directory [`Self::use_units`] answers with is held.
    #[must_use]
    pub fn uses_prepared(&self) -> bool {
        self.use_units.get().is_some()
    }

    /// The package or runtime that owns `target` for the external uses in files `within`
    /// accepts. Uses can name one address in a package and in a runtime, as `test` and
    /// `node:test` do: the greatest owner counts, whatever the order of the uses.
    ///
    /// `within` is asked once for a run of uses in one file: a name can have thousands of
    /// uses in files another layer answers for.
    pub fn external_target_owner(
        &self,
        target: &rift_protocol::identity::SymbolAddress,
        within: &dyn Fn(&rift_core::SourceUnitId) -> bool,
    ) -> Option<&rift_protocol::identity::SymbolNamespace> {
        use rift_protocol::identity::SymbolNamespace;
        let mut asked: Option<(&rift_core::SourceUnitId, bool)> = None;
        // The uses of one address stand in the order of their owners.
        self.external_occurrence_order
            .for_target(&self.static_resolution.external, target)
            .rev()
            .find(|&row| {
                if !matches!(
                    row.target_owner,
                    SymbolNamespace::Runtime { .. } | SymbolNamespace::Package { .. }
                ) {
                    return false;
                }
                let unit = row.binding.unit();
                if let Some((held, accepted)) = asked
                    && held == unit
                {
                    return accepted;
                }
                let accepted = within(unit);
                asked = Some((unit, accepted));
                accepted
            })
            .map(|row| &row.target_owner)
    }

    /// Static uses in resolution batch order, with repeated rows retained in their first batch.
    pub fn static_uses(&self) -> impl Iterator<Item = StaticUse<'_>> {
        self.static_uses_of(None)
    }

    /// The uses of [`Self::static_uses`] whose kind is one of `kinds`, in its order, and all
    /// of them without `kinds`. Two uses are the same only when their kinds are, so a use left
    /// out here changes nothing about the others.
    pub fn static_uses_of<'a>(
        &'a self,
        kinds: Option<&'a [rift_protocol::read::EdgeKind]>,
    ) -> impl Iterator<Item = StaticUse<'a>> + 'a {
        let resolved_modules = &self.captured_sources.resolved_modules;
        self.retained_uses(
            self.static_resolution
                .batches()
                .into_iter()
                .enumerate()
                .flat_map(move |(batch, rows)| {
                    let internal = rows
                        .internal
                        .iter()
                        .filter(|row| row.edge_kind.is_none() || row.edge_from.is_some())
                        .map(move |row| internal_use(row, rows.mode, resolved_modules));
                    let external = rows
                        .external
                        .iter()
                        .map(move |row| external_use(row, resolved_modules));
                    internal
                        .chain(external)
                        .filter(move |row| kinds.is_none_or(|kinds| kinds.contains(&row.kind)))
                        .map(move |row| (batch, row))
                }),
        )
    }

    /// How many static uses this publication retains: the length of [`Self::static_uses`].
    /// It adds up the held counts of the files, which the first read of any count makes.
    pub fn static_use_count(&self) -> usize {
        self.static_use_file_counts().values().sum()
    }

    /// How many static uses the files `within` accepts state, as [`Self::file_static_uses`]
    /// retains them. Each file's count is made once and held, so every overlay laid over
    /// this publication reads the counts of the files it answers for and counts none again.
    pub fn static_use_count_in(&self, within: &dyn Fn(&rift_core::SourceUnitId) -> bool) -> usize {
        self.static_use_file_counts()
            .iter()
            .filter(|(unit, _)| within(unit))
            .map(|(_, count)| *count)
            .sum()
    }

    /// How many static uses each file that states one retains. It reads every row of this
    /// publication once, on the first read, and is held with it.
    fn static_use_file_counts(
        &self,
    ) -> &std::collections::BTreeMap<rift_core::SourceUnitId, usize> {
        self.static_use_file_counts.get_or_init(|| {
            rift_tracing::traced!(
                component = "analysis",
                operation = "analysis.static_use_counts",
                {
                    self.static_use_files()
                        .keys()
                        .map(|unit| (unit.clone(), self.file_static_uses(unit).count()))
                        .collect()
                }
            )
        })
    }

    /// Keeps each use once: a row a batch repeats, or an earlier batch already stated,
    /// is dropped. Rows arrive with their batch, batches in order.
    fn retained_uses<'a>(
        &'a self,
        rows: impl Iterator<Item = (usize, StaticUse<'a>)> + 'a,
    ) -> impl Iterator<Item = StaticUse<'a>> + 'a {
        // The usual case is a single occurrence. Remember its first batch
        // and evidence together. Only a second spelling needs a separate set.
        let mut seen = std::collections::BTreeMap::new();
        let mut additional = std::collections::BTreeSet::new();
        rows.filter_map(move |(batch, row)| {
            let target = match &row.target {
                rift_provider::NormalizedTarget::Symbol(target) => (Some(target.clone()), None),
                rift_provider::NormalizedTarget::Contribution(target) => {
                    (None, Some(target.clone()))
                }
            };
            let owner = self.use_owner(&row);
            // The target binding tells apart the declarations of one address in each
            // crate that compiles a shared module, so each crate keeps its occurrence.
            let evidence = row
                .target_source
                .map(|source| (source.unit(), source.range().start(), source.range().end()));
            let key = (
                owner,
                target,
                row.kind,
                row.source.unit(),
                row.source.range().start(),
                row.source.range().end(),
                row.target_revision,
                evidence,
            );
            let spelling = (
                row.callee.map(|range| (range.start, range.end)),
                row.derivation,
            );
            match seen.entry(key) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert((batch, spelling));
                    Some(row)
                }
                std::collections::btree_map::Entry::Occupied(slot) => {
                    let (first, original) = slot.get();
                    (*first == batch
                        && spelling != *original
                        && additional.insert((slot.key().clone(), spelling)))
                    .then_some(row)
                }
            }
        })
    }

    /// Resolved occurrences for one canonical target in this captured publication.
    pub fn static_usages(
        &self,
        target: &rift_protocol::identity::SymbolAddress,
    ) -> impl Iterator<
        Item = (
            &rift_core::DeclarationBinding,
            rift_syntax::ByteRange,
            rift_core::FileKey,
            rift_core::ReferenceRole,
        ),
    > {
        self.static_usage_evidence(target)
            .map(|usage| (usage.binding, usage.range, usage.file_key, usage.role))
    }

    /// Each declaration this publication uses with the number of places that use it, in
    /// address order. A use of a package or runtime declaration counts nowhere. The rows are
    /// counted once, on the first read, and the counts are held with the publication.
    pub fn usage_counts(
        &self,
    ) -> impl Iterator<Item = (&rift_protocol::identity::SymbolAddress, u64)> {
        self.static_occurrence_order
            .counts(&self.static_resolution.occurrences)
    }

    /// The part of [`Self::usage_counts`] the file `unit` states.
    #[must_use]
    pub fn usage_counts_in(
        &self,
        unit: &rift_core::SourceUnitId,
    ) -> std::collections::BTreeMap<&rift_protocol::identity::SymbolAddress, u64> {
        let mut places = std::collections::BTreeSet::new();
        for rows in self.use_rows(unit, false) {
            for row in self.static_resolution.occurrences.range(rows).iter() {
                if let rift_provider::NormalizedTarget::Symbol(target) = &row.target
                    && row.is_usage()
                {
                    places.insert((target, row.place()));
                }
            }
        }
        let mut counts = std::collections::BTreeMap::new();
        for (target, _) in places {
            *counts.entry(target).or_default() += 1;
        }
        counts
    }

    /// Resolved physical usages, including each exact target coordinate the resolver selected.
    pub fn static_usage_evidence(
        &self,
        target: &rift_protocol::identity::SymbolAddress,
    ) -> impl Iterator<Item = StaticUsage<'_>> {
        self.ordered_static_usage_evidence(target)
            .map(|(_, usage)| usage)
    }

    /// The order within a target is by owner, resolution pass and source file.
    /// Two layers can merge these positions without looking at unrelated rows.
    pub fn ordered_static_usage_evidence(
        &self,
        target: &rift_protocol::identity::SymbolAddress,
    ) -> impl Iterator<Item = (impl Ord + '_, StaticUsage<'_>)> {
        let boundaries = self.static_resolution.batch_boundaries();
        let declared = self
            .static_occurrence_order
            .positioned(&self.static_resolution.occurrences, target)
            .map(move |(position, occurrence)| {
                (
                    (
                        None,
                        boundaries.order(false, position),
                        occurrence.binding.unit(),
                    ),
                    StaticUsage {
                        binding: &occurrence.binding,
                        range: occurrence.callee_range,
                        file_key: occurrence.source_identity.clone(),
                        role: occurrence.role,
                        target_source: occurrence.target_binding.as_ref(),
                        target_owner: None,
                        target_revision: None,
                    },
                )
            });
        let external = self
            .external_occurrence_order
            .positioned(&self.static_resolution.external, target)
            .map(move |(position, occurrence)| {
                (
                    (
                        Some(&occurrence.target_owner),
                        boundaries.order(true, position),
                        occurrence.binding.unit(),
                    ),
                    StaticUsage {
                        binding: &occurrence.binding,
                        range: occurrence.callee_range,
                        file_key: occurrence.source_identity.clone(),
                        role: occurrence.role,
                        target_source: occurrence.target_binding.as_ref(),
                        target_owner: Some(&occurrence.target_owner),
                        target_revision: occurrence.target_revision.as_ref(),
                    },
                )
            });
        declared.chain(external)
    }

    /// Sites the static pass left without a target, counted per edge kind. A site counts
    /// when neither a selected source nor a named dependency or standard library
    /// declares what it spells.
    #[must_use]
    pub const fn static_targets_omitted(
        &self,
    ) -> &std::collections::BTreeMap<rift_protocol::read::EdgeKind, u64> {
        &self.static_resolution.omitted
    }

    /// Sites of one source unit the static pass left without a target, counted per edge
    /// kind. Absent for a unit whose call coverage is unavailable.
    #[must_use]
    pub fn static_targets_omitted_in(
        &self,
        unit: &rift_core::SourceUnitId,
    ) -> Option<&std::collections::BTreeMap<rift_protocol::read::EdgeKind, u64>> {
        self.static_resolution
            .edge_calls
            .get(unit)
            .filter(|coverage| !coverage.unavailable)
            .map(|coverage| &coverage.omitted)
    }

    /// Number of captured sources that could not supply static evidence.
    #[must_use]
    pub const fn static_sources_unavailable(&self) -> usize {
        self.static_resolution.unavailable_sources
    }

    #[cfg(test)]
    pub(crate) fn from_graph(graph: NormalizedGraph, syntax_provider: ProviderId) -> Self {
        let definitions = owners::UnitDefinitions::build(&graph);
        let modules = definitions.edge_modules.clone();
        let definitions = Arc::new(definitions);
        Self {
            graph,
            modules,
            syntax_provider,
            rust_target: None,
            static_resolution: StaticResolution::default(),
            static_occurrence_order: Arc::default(),
            external_occurrence_order: Arc::default(),
            static_use_files: Arc::default(),
            static_call_gaps: std::sync::OnceLock::new(),
            static_use_file_counts: std::sync::OnceLock::new(),
            use_units: std::sync::OnceLock::new(),
            use_preparation: UsePreparation::default(),
            file_users: std::sync::OnceLock::new(),
            outside_modules: std::collections::BTreeSet::new(),
            rust_crates: std::collections::BTreeMap::new(),
            apart: captured::RowsApart::default(),
            binding_dependents: Arc::default(),
            captured_sources: captured::AdmittedSources::default(),
            typescript_resolution: Arc::default(),
            cargo_manifests: Arc::default(),
            rust_module_cache: None,
            typescript_module_cache: None,
            python_module_cache: None,
            placed_tree: None,
            placed_context: None,
            #[cfg(test)]
            placed_files: 0,
            definitions,
            answered: None,
        }
    }

    /// Returns the exact captured syntax Contribution for a provider-local identity.
    #[must_use]
    pub fn syntax_contribution(&self, provider_symbol: &str) -> Option<&rift_core::Contribution> {
        let publication = self.graph.publications().provider(&self.syntax_provider)?;
        let key = rift_core::ContributionKey::new(
            self.syntax_provider.clone(),
            publication.revision(),
            ProviderSymbolId::for_symbol(provider_symbol).ok()?,
        );
        self.graph.contribution(&key)
    }

    /// Assembles readable symbol for syntax provider-local identity.
    #[must_use]
    pub fn assembled(&self, provider_symbol: &str) -> Option<AssembledSymbol> {
        let reference = ContributionReference::new(
            self.syntax_provider.clone(),
            ProviderSymbolId::for_symbol(provider_symbol).ok()?,
        );
        let record = self
            .graph
            .record_at(self.graph.record_position_for(&reference)?)?;
        SymbolAssembler::assemble(
            &self.graph,
            &record,
            std::slice::from_ref(&self.syntax_provider),
        )
    }

    /// The provider key for a syntax declaration, shared with the publication
    /// when the provider admitted it.
    ///
    /// # Errors
    ///
    /// Returns an error if the declaration address is invalid.
    pub fn declaration_key(
        &self,
        address: &str,
    ) -> Result<ProviderSymbolId, rift_error::RiftError> {
        let key = ProviderSymbolId::for_symbol(address)?;
        Ok(self
            .graph
            .publications()
            .provider(&self.syntax_provider)
            .and_then(|syntax| syntax.symbol_key(&key))
            .cloned()
            .unwrap_or(key))
    }

    /// Position of the normalized record that holds a syntax provider-local identity.
    ///
    /// Declarations merged into one record share its position, so a pass over every
    /// declaration answers [`Self::readable_identity_at`] once per record.
    #[must_use]
    pub fn record_position(&self, provider_symbol: &str) -> Option<usize> {
        let reference = ContributionReference::new(
            self.syntax_provider.clone(),
            ProviderSymbolId::for_symbol(provider_symbol).ok()?,
        );
        self.graph.record_position_for(&reference)
    }

    /// Established identity of the record at `position` when that record assembles into a
    /// readable symbol.
    ///
    /// Answers what [`Self::assembled`] followed by its portable facts and identity answers,
    /// without assembling the record's references, edges, and presentation.
    #[must_use]
    pub fn readable_identity_at(
        &self,
        position: usize,
    ) -> Option<&rift_protocol::identity::SymbolAddress> {
        let identity = self.graph.record_state(position)?.1?;
        self.graph
            .record_assembles_facts(position)
            .then_some(identity)
    }

    /// Assembles one captured record, including records with no source declaration.
    #[must_use]
    pub fn assembled_record(&self, record: &rift_core::SymbolRecord) -> Option<AssembledSymbol> {
        #[cfg(test)]
        RECORD_SCANS.set(RECORD_SCANS.get() + 1);
        SymbolAssembler::assemble(
            &self.graph,
            record,
            std::slice::from_ref(&self.syntax_provider),
        )
    }

    /// Assembles the portable facts used to validate one record's physical declarations.
    /// A caller that projects relationships uses [`Self::assembled_record`].
    #[must_use]
    pub fn assembled_declaration_facts(
        &self,
        record: &rift_core::SymbolRecord,
    ) -> Option<AssembledSymbol> {
        SymbolAssembler::assemble_declaration_facts(
            &self.graph,
            record,
            std::slice::from_ref(&self.syntax_provider),
        )
    }

    /// The references and edges of the captured graph by the Contribution that supplies
    /// them, for a caller that assembles every record.
    #[must_use]
    pub fn assembly_sources(&self) -> rift_provider::AssemblySources {
        rift_provider::AssemblySources::new(&self.graph)
    }

    /// Assembles one captured record as [`Self::assembled_record`] does, reading its
    /// references and edges from `sources`.
    #[must_use]
    pub fn assembled_record_from(
        &self,
        sources: &rift_provider::AssemblySources,
        record: &rift_core::SymbolRecord,
    ) -> Option<AssembledSymbol> {
        SymbolAssembler::assemble_from(
            &self.graph,
            sources,
            record,
            std::slice::from_ref(&self.syntax_provider),
        )
    }

    /// Assembles one symbol from declarations this publication and the one it lies over
    /// hold, as [`Self::assembled_record`] assembles the one record of a whole tree.
    #[must_use]
    pub fn assembled_members(
        &self,
        identity: &rift_protocol::identity::SymbolAddress,
        members: Vec<rift_provider::RankedMember<'_>>,
    ) -> Option<AssembledSymbol> {
        SymbolAssembler::assemble_members(
            self.graph.index_revision(),
            identity,
            members,
            std::slice::from_ref(&self.syntax_provider),
        )
    }
}

impl WorkspaceSemantics {
    /// The memory the held modules of each language take.
    fn retained_module_caches<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (rust, tracker) = match &self.rust_module_cache {
            Some(namespace) => rift_protocol::retained_arc_material(
                namespace,
                tracker,
                crate::analyzer::module::RustModuleCache::retained_size,
            ),
            None => (0, tracker),
        };
        let (typescript, tracker) = match &self.typescript_module_cache {
            Some(namespace) => rift_protocol::retained_arc_material(
                namespace,
                tracker,
                crate::analyzer::module::TypeScriptModuleCache::retained_size,
            ),
            None => (0, tracker),
        };
        let (python, tracker) = match &self.python_module_cache {
            Some(namespace) => rift_protocol::retained_arc_material(
                namespace,
                tracker,
                crate::analyzer::module::PythonModuleCache::retained_size,
            ),
            None => (0, tracker),
        };
        (
            rust.saturating_add(typescript).saturating_add(python),
            tracker,
        )
    }

    /// The memory of the tree the files were placed in and of the texts read beside it.
    fn retained_placed_tree<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (tree, tracker) = match &self.placed_tree {
            Some(tree) => tree.retained_size(tracker),
            None => (0, tracker),
        };
        let (context, tracker) = match &self.placed_context {
            Some(context) => rift_protocol::retained_arc_material(
                context,
                tracker,
                captured::PlacedContext::retained_size,
            ),
            None => (0, tracker),
        };
        (tree.saturating_add(context), tracker)
    }
}

impl get_size2::GetSize for WorkspaceSemantics {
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
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.graph, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.modules, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.syntax_provider, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.outside_modules, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.rust_crates, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        for paths in [&self.apart.placed, &self.apart.published] {
            let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(paths, tracker);
            bytes = bytes.saturating_add(field);
            tracker = next;
        }
        let (field, tracker) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.binding_dependents, tracker);
        bytes = bytes.saturating_add(field);
        let (captured, tracker) = self.captured_sources.retained_size(tracker);
        bytes = bytes.saturating_add(captured);
        let (manifests, tracker) = rift_protocol::retained_arc_material(
            &self.cargo_manifests,
            tracker,
            crate::analyzer::module::CargoManifests::retained_size,
        );
        bytes = bytes.saturating_add(manifests);
        let (configuration, tracker) = rift_protocol::retained_arc_material(
            &self.typescript_resolution,
            tracker,
            crate::analyzer::module::typescript::ResolutionModes::retained_size,
        );
        bytes = bytes.saturating_add(configuration);
        let (modules, tracker) = self.retained_module_caches(tracker);
        bytes = bytes.saturating_add(modules);
        let (placed, tracker) = self.retained_placed_tree(tracker);
        bytes = bytes.saturating_add(placed);
        let (definitions, tracker) = rift_protocol::retained_arc_material(
            &self.definitions,
            tracker,
            owners::UnitDefinitions::retained_heap,
        );
        bytes = bytes.saturating_add(definitions);
        let (static_resolution, tracker) = self.static_resolution.retained_size(tracker);
        let (ordering, tracker) = rift_protocol::retained_arc_material(
            &self.static_occurrence_order,
            tracker,
            crate::static_resolution::UsageOrder::retained_size,
        );
        let (external_ordering, tracker) = rift_protocol::retained_arc_material(
            &self.external_occurrence_order,
            tracker,
            crate::static_resolution::UsageOrder::retained_size,
        );
        let files = self.static_use_files.get().map_or(0, |runs| {
            let directory = rift_protocol::btree_material_bytes::<
                rift_core::SourceUnitId,
                Vec<UseRun>,
            >(runs.len());
            runs.values().fold(directory, |bytes, runs| {
                bytes.saturating_add(
                    runs.capacity()
                        .saturating_mul(std::mem::size_of::<UseRun>()),
                )
            })
        });
        let files = self
            .use_units
            .get()
            .map_or(files, |units| files.saturating_add(units.retained_bytes()));
        let files = self
            .file_users
            .get()
            .map_or(files, |users| files.saturating_add(users.retained_bytes()));
        (
            bytes
                .saturating_add(static_resolution)
                .saturating_add(ordering)
                .saturating_add(external_ordering)
                .saturating_add(files),
            tracker,
        )
    }
}

#[cfg(test)]
mod tests {

    use rift_core::ProjectPath;
    use rift_syntax::{DocumentPlacement, SyntaxLimits, SyntaxSource, registry};

    use super::{PlacedDocument, WorkspaceSemantics};

    fn document() -> rift_syntax::SyntaxDocument {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::document").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("src/lib.rs").expect("path");
        registry::provider_for_extension("rs")
            .expect("rust provider")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "pub fn beacon() {}\n",
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("document")
    }

    #[test]
    fn local_rust_publications_state_the_target_used_for_resolution() {
        use crate::{
            ExactPackageLimits, IndexedFile, ModulePlacementInput, PackageSource, RustTarget,
        };

        let syntax = document();
        let file = IndexedFile::new(
            syntax.path().clone(),
            std::sync::Arc::new("pub fn beacon() {}\n".to_owned()),
            syntax.source_identity().expect("identity").clone(),
            false,
            syntax,
        );
        let sources =
            [PackageSource::new(file.path(), file.source()).with_identity(file.file_key())];
        // The workspace language alone does not identify Rust files in a mixed tree.
        let language = super::ShippedLanguage::JavaScript.language();
        let project = ModulePlacementInput::project(
            &rift_protocol::identity::SymbolNamespace::Local,
            &language,
            &sources,
            &[],
            &[],
            ExactPackageLimits::new(8, 65_536),
        )
        .expect("project");
        let windows = RustTarget::from_triple("x86_64-pc-windows-msvc").expect("Windows");
        for (input, expected) in [
            (project, RustTarget::host()),
            (project.with_rust_target(Some(windows)), Some(windows)),
            (project.with_rust_target(None), None),
        ] {
            let built = WorkspaceSemantics::build_captured_project_facts(input, &[&file], 1, None)
                .expect("local Rust publication");
            assert_eq!(
                built.semantics.rust_target(),
                expected.map(RustTarget::triple)
            );
        }
    }

    #[test]
    fn syntax_graph_assembles_existing_symbol_fqdn() {
        let document = document();
        let identity = crate::PackageAnalyzer::symbol_address(
            &(rift_protocol::identity::SymbolNamespace::Local),
            document.language(),
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["fixture".to_owned()],
                vec!["beacon".to_owned()],
            ),
        )
        .expect("canonical fixture identity");
        let identity = rift_protocol::identity::SymbolAddress::parse(identity.as_str())
            .expect("fixture symbol");
        let placement = DocumentPlacement::project(&document)
            .expect("physical project placement")
            .with_identity_anchors(std::collections::BTreeMap::from([(
                "beacon".to_owned(),
                identity.clone(),
            )]));
        let semantics = WorkspaceSemantics::build_placed(
            &[PlacedDocument {
                document: &document,
                placement,
            }],
            7,
            None,
        )
        .expect("semantics")
        .semantics;
        let assembled = semantics
            .assembled("rift://declaration/rust/src/lib.rs/beacon")
            .expect("assembled symbol");
        assert_eq!(
            assembled
                .identity()
                .map(rift_protocol::identity::SymbolAddress::as_str),
            Some(identity.as_str())
        );
        assert_eq!(assembled.index_revision().get(), 7);
        assert_eq!(semantics.graph().records().len(), 1);
    }

    #[test]
    fn compact_facts_build_same_graph_as_complete_document() {
        let document = document();
        let placement = DocumentPlacement::project(&document).expect("project placement");
        let complete = WorkspaceSemantics::build_placed(
            &[PlacedDocument {
                document: &document,
                placement,
            }],
            7,
            None,
        )
        .expect("complete document semantics");
        let facts = document.shared_facts();
        let compact =
            WorkspaceSemantics::build_project_facts([(facts.as_ref(), document.path())], 7, None)
                .expect("compact facts semantics");

        assert_eq!(
            compact.semantics.graph().records(),
            complete.semantics.graph().records()
        );
    }

    #[test]
    fn zero_revision_has_registered_identity() {
        let error =
            WorkspaceSemantics::build(std::iter::empty(), 0, None).expect_err("zero revision");
        assert_eq!(error.slug().as_str(), "rift.core.revision_zero");
        assert!(!error.to_string().is_empty());
    }

    /// The syntax publication is the only publication a build carries, so the set holds
    /// one provider whatever the documents are.
    #[test]
    fn test_build_publishes_the_syntax_provider_alone() {
        let document = document();
        let semantics = WorkspaceSemantics::build([&document], 3, None)
            .expect("semantics")
            .semantics;
        let syntax =
            rift_core::ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID).expect("provider identity");
        assert!(semantics.graph().publications().provider(&syntax).is_some());
        assert_eq!(semantics.graph().publications().provider_count(), 1);
    }

    #[test]
    fn test_source_unit_error_keeps_registered_identity() {
        let unit_error = rift_core::SourceUnitId::parse("not-a-source-unit")
            .expect_err("a malformed unit identity is refused");
        assert!(
            unit_error
                .slug()
                .as_str()
                .starts_with("rift.core.source_unit_id_")
        );
        assert!(!unit_error.to_string().is_empty());
    }
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static RECORD_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
