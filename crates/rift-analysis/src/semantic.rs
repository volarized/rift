use std::sync::Arc;

mod captured;
pub(crate) mod owners;
pub use captured::PreparedProjectSemantics;

use rift_core::{
    ContributionReference, IndexRevision, ProjectPath, ProviderId, ProviderRevision,
    ProviderSymbolId, SourceRevision, TreeRevision,
};
use rift_error::{ErrorContext, ErrorValue, RiftError};
use rift_provider::{
    AssembledSymbol, NormalizedGraph, Normalizer, PROVIDERS_MAX_DEFAULT, PublicationLimits,
    PublicationSet, SymbolAssembler,
};
use rift_syntax::{
    DocumentPlacement, SYNTAX_PROVIDER_ID, ShippedLanguage, SyntaxDocument, SyntaxFacts,
    SyntaxPublicationBuilder,
};

use crate::static_resolution::{
    StaticOccurrence, StaticReplay, StaticReplaySource, StaticResolution, StaticSource,
};

/// Publication bounds for a build that holds at most `declarations_max` declarations.
///
/// The workspace index publishes one provider, so the set bound is the per-provider bound.
/// The caller states the capacity it owns: a workspace build passes the `[source]` table's
/// `declarations`, a package analysis its accepted `ExactPackageLimits` bound.
///
/// # Errors
///
/// Returns [`RiftError`] when `declarations_max` is zero.
fn publication_limits(declarations_max: usize) -> Result<PublicationLimits, RiftError> {
    PublicationLimits::new(PROVIDERS_MAX_DEFAULT, declarations_max, declarations_max)
}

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

/// Contribution graph captured by one workspace index publication.
#[derive(Debug)]
pub struct WorkspaceSemantics {
    graph: NormalizedGraph,
    modules:
        std::collections::BTreeMap<rift_core::SourceUnitId, rift_protocol::identity::SymbolAddress>,
    syntax_provider: ProviderId,
    static_resolution: StaticResolution,
    static_occurrence_order: Arc<crate::static_resolution::UsageOrder>,
    /// External occurrences by target, then position.
    external_occurrence_order: Vec<usize>,
    outside_modules: std::collections::BTreeSet<rift_core::SourceUnitId>,
    rust_crates: std::collections::BTreeMap<rift_core::SourceUnitId, String>,
    binding_dependents: Arc<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>>,
    captured_sources: captured::AdmittedSources,
    rust_module_cache: Option<Arc<crate::analyzer::module::RustModuleCache>>,
    typescript_module_cache: Option<Arc<crate::analyzer::module::TypeScriptModuleCache>>,
    definitions: Arc<owners::UnitDefinitions>,
}

/// One established usage and the physical declaration its resolver selected.
#[derive(Clone, Copy, Debug)]
pub struct StaticUsage<'a> {
    /// Parent occurrence and source unit.
    pub binding: &'a rift_core::DeclarationBinding,
    /// Byte range of the target token in the source.
    pub range: rift_syntax::ByteRange,
    /// Identity key of the captured source.
    pub digest: rift_core::FileDigest,
    /// Role the resolver established at the source token.
    pub role: rift_core::ReferenceRole,
    /// Target declaration address when it was established by the resolver.
    pub target_source: Option<&'a rift_core::DeclarationBinding>,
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
    /// The documents the publication had no room for, in the order they were offered.
    pub beyond_declaration_bound: Vec<ProjectPath>,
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
    previous_usages: Option<Arc<crate::static_resolution::UsageOrder>>,
    definition_reuse: Option<owners::DefinitionReuse>,
    /// Documents outside the publication's declaration capacity.
    pub beyond_declaration_bound: Vec<ProjectPath>,
    /// Documents whose contributions were refused.
    pub refused_contributions: Vec<(ProjectPath, RiftError)>,
}

impl PreparedSemantics {
    /// Builds the graph after the caller has handled omitted documents.
    ///
    /// # Errors
    /// Returns a typed error when graph validation fails.
    pub fn build(self, previous: Option<&NormalizedGraph>) -> Result<BuiltSemantics, RiftError> {
        self.build_with_external(previous, None, None, None)
    }

    fn build_with_external(
        self,
        previous: Option<&NormalizedGraph>,
        external: Option<&ExternalTarget<'_>>,
        static_inputs: Option<StaticInputs<'_, '_>>,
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
        let static_resolution = match static_inputs {
            Some((sources, shared, input))
                if self.beyond_declaration_bound.is_empty()
                    && self.refused_contributions.is_empty() =>
            {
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
        };
        let mut modules = definitions.edge_modules.clone();
        modules.extend(self.modules);
        let mut semantics = WorkspaceSemantics {
            graph,
            modules,
            syntax_provider,
            static_resolution: StaticResolution::default(),
            static_occurrence_order: Arc::default(),
            external_occurrence_order: Vec::new(),
            outside_modules: std::collections::BTreeSet::new(),
            rust_crates: std::collections::BTreeMap::new(),
            binding_dependents: Arc::default(),
            captured_sources: captured::AdmittedSources::default(),
            rust_module_cache: None,
            typescript_module_cache: None,
            definitions,
        };
        semantics.hold_static_resolution(static_resolution, self.previous_usages.as_ref());
        Ok(BuiltSemantics {
            semantics,
            beyond_declaration_bound: self.beyond_declaration_bound,
            refused_contributions: self.refused_contributions,
        })
    }
}

type ExternalTarget<'input> = dyn Fn(&rift_core::ContributionReference) -> Option<rift_protocol::identity::SymbolAddress>
    + 'input;
type StaticInputs<'call, 'source> = (
    &'call [StaticSource<'source>],
    &'call [StaticSource<'source>],
    &'call crate::ModulePlacementInput<'source>,
);

impl StaticResolution {
    fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let external_inline = self.external.capacity().saturating_mul(std::mem::size_of::<
            crate::static_resolution::ExternalOccurrence,
        >());
        let (external, tracker) = self.external.iter().fold(
            (external_inline, tracker),
            |(bytes, tracker), occurrence| {
                let (contribution, tracker) = get_size2::GetSize::get_heap_size_with_tracker(
                    &occurrence.target_binding,
                    tracker,
                );
                let (revision, tracker) = get_size2::GetSize::get_heap_size_with_tracker(
                    &occurrence.target_revision,
                    tracker,
                );
                (
                    bytes
                        .saturating_add(occurrence.target.as_str().len())
                        .saturating_add(contribution)
                        .saturating_add(revision),
                    tracker,
                )
            },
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
    /// Encodes this path's checked static replay artifact for a repository generation.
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
        let coverage = &self.static_resolution.edge_calls;
        let Some(selected) = coverage.get(unit) else {
            return false;
        };
        if let Some(range) = range {
            return !selected.unavailable
                && !selected
                    .unresolved
                    .iter()
                    .any(|site| range.encloses(*site) || site.encloses(range));
        }
        let Some(language) = ShippedLanguage::from_language(&selected.language)
            .map(ShippedLanguage::without_dialect)
        else {
            return false;
        };
        coverage
            .values()
            .filter(|source| {
                let source = ShippedLanguage::from_language(&source.language)
                    .map(ShippedLanguage::without_dialect);
                match language {
                    ShippedLanguage::JavaScript | ShippedLanguage::TypeScript => matches!(
                        source,
                        Some(ShippedLanguage::JavaScript | ShippedLanguage::TypeScript)
                    ),
                    _ => source == Some(language),
                }
            })
            .all(|source| !source.unavailable && source.unresolved.is_empty())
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
        declarations_max: usize,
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
        Self::build_placed(&placed, declarations_max, revision, previous)
    }

    /// Builds the publication and one normalized graph over documents the caller placed.
    ///
    /// The publication holds `declarations_max` declarations. A document that would cross
    /// that bound stops the pass: it and every document after it are named in
    /// [`BuiltSemantics::beyond_declaration_bound`], so the index leaves them out and
    /// serves what fits instead of refusing the whole build. Stopping at the first document
    /// that does not fit is the rule the file bound already follows, so which documents
    /// survive does not depend on how the walk happened to order them.
    ///
    /// A document whose declarations the syntax publication refuses for any other reason
    /// names itself in the error, so the index can leave that one file out instead.
    ///
    /// # Errors
    ///
    /// Returns a typed error when publication or graph validation fails.
    pub fn build_placed(
        documents: &[PlacedDocument<'_>],
        declarations_max: usize,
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
        Self::build_facts_placed(&facts, declarations_max, revision, previous)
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
        declarations_max: usize,
        revision: u64,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        Self::prepare_project_facts(documents, declarations_max, revision)?.build(previous)
    }

    /// Admits project declarations before graph construction.
    ///
    /// # Errors
    /// Returns a typed error when source placement or publication validation fails.
    pub fn prepare_project_facts<'a>(
        documents: impl IntoIterator<Item = (&'a SyntaxFacts, &'a ProjectPath)>,
        declarations_max: usize,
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
        Self::prepare_facts_placed(&placed, declarations_max, revision, true)
    }

    /// Builds one publication and graph over compact syntax facts with explicit source paths.
    ///
    /// # Errors
    ///
    /// Returns a typed error when publication or graph validation fails.
    pub fn build_facts_placed(
        documents: &[PlacedFacts<'_>],
        declarations_max: usize,
        revision: u64,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        Self::prepare_facts_placed(documents, declarations_max, revision, false)?.build(previous)
    }

    pub(crate) fn build_facts_placed_with_external(
        documents: &[PlacedFacts<'_>],
        declarations_max: usize,
        revision: u64,
        external: &ExternalTarget<'_>,
        static_inputs: StaticInputs<'_, '_>,
        binding_slots: &mut rift_syntax::PackageBindingSlots,
    ) -> Result<BuiltSemantics, RiftError> {
        let ordinary = documents.len().saturating_sub(static_inputs.1.len());
        Self::prepare_facts_with(
            documents,
            declarations_max,
            revision,
            false,
            None,
            |index, placed, builder| {
                if index >= ordinary {
                    return builder.add_facts_placed(placed.facts, &placed.placement);
                }
                builder.add_facts_placed_with_bindings(
                    placed.facts,
                    &placed.placement,
                    binding_slots,
                )
            },
        )?
        .build_with_external(None, Some(external), Some(static_inputs), None)
    }

    fn prepare_facts_placed(
        documents: &[PlacedFacts<'_>],
        declarations_max: usize,
        revision: u64,
        collect_refused_contributions: bool,
    ) -> Result<PreparedSemantics, RiftError> {
        Self::prepare_facts_with(
            documents,
            declarations_max,
            revision,
            collect_refused_contributions,
            None,
            |_, placed, builder| builder.add_facts_placed(placed.facts, &placed.placement),
        )
    }

    fn prepare_facts_with(
        documents: &[PlacedFacts<'_>],
        declarations_max: usize,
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
        let limits = publication_limits(declarations_max)?;
        let mut builder = SyntaxPublicationBuilder::new(
            provider_revision,
            source_revision,
            tree_revision,
            limits,
        )?;
        let mut beyond_declaration_bound = Vec::new();
        let mut refused_contributions = Vec::new();
        for (offered, placed) in documents.iter().enumerate() {
            if placed
                .facts
                .primary_symbols_len()
                .saturating_add(placed.placement.aliases_count())
                > builder.declarations_remaining()
            {
                beyond_declaration_bound = documents[offered..]
                    .iter()
                    .map(|left_out| left_out.path.clone())
                    .collect();
                break;
            }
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
        let publications = Arc::new(PublicationSet::empty(limits).replaced(publication)?);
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
            beyond_declaration_bound,
            refused_contributions,
        })
    }

    /// Returns captured normalized graph.
    #[must_use]
    pub const fn graph(&self) -> &NormalizedGraph {
        &self.graph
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
        previous: Option<&Arc<crate::static_resolution::UsageOrder>>,
    ) {
        self.static_occurrence_order = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_usage_index",
            { crate::static_resolution::UsageOrder::build(&resolution.occurrences, previous) }
        );
        self.external_occurrence_order = (0..resolution.external.len()).collect();
        self.external_occurrence_order
            .sort_unstable_by_key(|&index| (&resolution.external[index].target, index));
        self.static_resolution = resolution;
    }

    /// Leaves the static pass to a later publication of the same sources: this one holds
    /// no static occurrence and reports unavailable call coverage for every unit.
    pub(crate) fn defer_static_resolution(&mut self, sources: &[StaticSource<'_>]) {
        self.static_resolution = crate::static_resolution::deferred(sources);
        self.static_occurrence_order = Arc::default();
        self.external_occurrence_order = Vec::new();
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

    /// Static uses in resolution batch order, with repeated rows retained in their first batch.
    pub fn static_uses(&self) -> impl Iterator<Item = StaticUse<'_>> {
        use rift_protocol::read::EdgeDerivation;
        let mut seen = std::collections::BTreeSet::new();
        let mut current = std::collections::BTreeSet::new();
        let mut batch_seen = std::collections::BTreeSet::new();
        let mut position = 0;
        self.static_resolution
            .batches()
            .into_iter()
            .enumerate()
            .flat_map(|(batch, rows)| {
                let internal = rows
                    .internal
                    .iter()
                    .filter(|row| row.edge_kind.is_none() || row.edge_from.is_some())
                    .map(move |row| StaticUse {
                        source: &row.binding,
                        callee: (row.role == rift_core::ReferenceRole::Call)
                            .then_some(row.callee_range),
                        kind: row
                            .edge_kind
                            .unwrap_or_else(|| crate::static_resolution::role_kind(row.role)),
                        derivation: if row.edge_kind.is_some() {
                            EdgeDerivation::Syntax
                        } else {
                            EdgeDerivation::Resolution
                        },
                        owner: row.edge_from.as_ref(),
                        target: row.target.clone(),
                        target_owner: None,
                        target_source: row.target_binding.as_ref(),
                        target_revision: None,
                        file_module: rows.mode,
                    });
                let external = rows.external.iter().map(|row| StaticUse {
                    source: &row.binding,
                    callee: (row.role == rift_core::ReferenceRole::Call)
                        .then_some(row.callee_range),
                    kind: row
                        .edge_kind
                        .unwrap_or_else(|| crate::static_resolution::role_kind(row.role)),
                    derivation: if row.declared {
                        EdgeDerivation::Resolution
                    } else {
                        EdgeDerivation::Syntax
                    },
                    owner: row.edge_from.as_ref(),
                    target: rift_provider::NormalizedTarget::Symbol(row.target.clone()),
                    target_owner: Some(&row.target_owner),
                    target_source: row.target_binding.as_ref(),
                    target_revision: row.target_revision.as_ref(),
                    file_module: FileModuleUse::None,
                });
                internal.chain(external).map(move |row| (batch, row))
            })
            .filter_map(move |(batch, row)| {
                let target = match &row.target {
                    rift_provider::NormalizedTarget::Symbol(target) => (Some(target.clone()), None),
                    rift_provider::NormalizedTarget::Contribution(target) => {
                        (None, Some(target.clone()))
                    }
                };
                if batch != position {
                    seen.append(&mut current);
                    batch_seen.clear();
                    position = batch;
                }
                let owner = self.use_owner(&row);
                let key = (
                    owner,
                    target,
                    row.kind,
                    row.source.unit(),
                    row.source.range().start(),
                    row.source.range().end(),
                    row.target_revision,
                );
                let evidence = row
                    .target_source
                    .map(|source| (source.unit(), source.range().start(), source.range().end()));
                let equal = (
                    key.clone(),
                    row.callee.map(|range| (range.start, range.end)),
                    row.derivation,
                    evidence,
                );
                let retain = !seen.contains(&key) && batch_seen.insert(equal);
                current.insert(key);
                retain.then_some(row)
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
            rift_core::ReferenceRole,
        ),
    > {
        self.static_usage_evidence(target)
            .map(|usage| (usage.binding, usage.range, usage.role))
    }

    /// Resolved physical usages, including each exact target coordinate the resolver selected.
    pub fn static_usage_evidence(
        &self,
        target: &rift_protocol::identity::SymbolAddress,
    ) -> impl Iterator<Item = StaticUsage<'_>> {
        let declared = self
            .static_occurrence_order
            .for_target(&self.static_resolution.occurrences, target)
            .map(|occurrence| StaticUsage {
                binding: &occurrence.binding,
                range: occurrence.callee_range,
                digest: occurrence.source_identity,
                role: occurrence.role,
                target_source: occurrence.target_binding.as_ref(),
                target_revision: None,
            });
        let external = &self.static_resolution.external;
        let start = self
            .external_occurrence_order
            .partition_point(|index| external[*index].target < *target);
        let end = self
            .external_occurrence_order
            .partition_point(|index| external[*index].target <= *target);
        let external = self.external_occurrence_order[start..end]
            .iter()
            .map(|index| {
                let occurrence = &external[*index];
                StaticUsage {
                    binding: &occurrence.binding,
                    range: occurrence.callee_range,
                    digest: occurrence.source_identity,
                    role: occurrence.role,
                    target_source: occurrence.target_binding.as_ref(),
                    target_revision: occurrence.target_revision.as_ref(),
                }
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
            static_resolution: StaticResolution::default(),
            static_occurrence_order: Arc::default(),
            external_occurrence_order: Vec::new(),
            outside_modules: std::collections::BTreeSet::new(),
            rust_crates: std::collections::BTreeMap::new(),
            binding_dependents: Arc::default(),
            captured_sources: captured::AdmittedSources::default(),
            rust_module_cache: None,
            typescript_module_cache: None,
            definitions,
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
    pub fn assembly_sources(&self) -> rift_provider::AssemblySources<'_> {
        rift_provider::AssemblySources::new(&self.graph)
    }

    /// Assembles one captured record as [`Self::assembled_record`] does, reading its
    /// references and edges from `sources`.
    #[must_use]
    pub fn assembled_record_from(
        &self,
        sources: &rift_provider::AssemblySources<'_>,
        record: &rift_core::SymbolRecord,
    ) -> Option<AssembledSymbol> {
        SymbolAssembler::assemble_from(
            &self.graph,
            sources,
            record,
            std::slice::from_ref(&self.syntax_provider),
        )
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
        let (field, tracker) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.binding_dependents, tracker);
        bytes = bytes.saturating_add(field);
        let (captured, tracker) = self.captured_sources.retained_size(tracker);
        bytes = bytes.saturating_add(captured);
        let (namespace, tracker) = match &self.rust_module_cache {
            Some(namespace) => rift_protocol::retained_arc_material(
                namespace,
                tracker,
                crate::analyzer::module::RustModuleCache::retained_size,
            ),
            None => (0, tracker),
        };
        bytes = bytes.saturating_add(namespace);
        let (typescript, tracker) = match &self.typescript_module_cache {
            Some(namespace) => rift_protocol::retained_arc_material(
                namespace,
                tracker,
                crate::analyzer::module::TypeScriptModuleCache::retained_size,
            ),
            None => (0, tracker),
        };
        bytes = bytes.saturating_add(typescript);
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
        let external_ordering = self
            .external_occurrence_order
            .capacity()
            .saturating_mul(std::mem::size_of::<usize>());
        (
            bytes
                .saturating_add(static_resolution)
                .saturating_add(ordering)
                .saturating_add(external_ordering),
            tracker,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use rift_core::ProjectPath;
    use rift_syntax::{DocumentPlacement, SyntaxLimits, SyntaxSource, registry};

    use super::{PlacedDocument, WorkspaceSemantics, publication_limits};

    fn document() -> rift_syntax::SyntaxDocument {
        let path = ProjectPath::new("src/lib.rs").expect("path");
        registry::provider_for_extension("rs")
            .expect("rust provider")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "pub fn beacon() {}\n",
                    identity: Some(rift_core::FileDigest::of("pub fn beacon() {}\n".as_bytes())),
                },
                SyntaxLimits::default(),
            )
            .expect("document")
    }

    /// One document declaring `count` functions, filed at `path`.
    fn declaring(path: &str, count: usize) -> rift_syntax::SyntaxDocument {
        let path = ProjectPath::new(path.to_owned()).expect("path");
        let mut text = String::new();
        for index in 0..count {
            writeln!(text, "pub fn beacon_{index}() {{}}").expect("a string write succeeds");
        }
        registry::provider_for_extension("rs")
            .expect("rust provider")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &text,
                    identity: Some(rift_core::FileDigest::of(text.as_bytes())),
                },
                SyntaxLimits::default(),
            )
            .expect("document")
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
            1,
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
            1,
            7,
            None,
        )
        .expect("complete document semantics");
        let facts = document.shared_facts();
        let compact = WorkspaceSemantics::build_project_facts(
            [(facts.as_ref(), document.path())],
            1,
            7,
            None,
        )
        .expect("compact facts semantics");

        assert_eq!(
            compact.semantics.graph().records(),
            complete.semantics.graph().records()
        );
        assert_eq!(
            compact.beyond_declaration_bound,
            complete.beyond_declaration_bound
        );
    }

    #[test]
    fn zero_revision_has_registered_identity() {
        let error =
            WorkspaceSemantics::build(std::iter::empty(), 1, 0, None).expect_err("zero revision");
        assert_eq!(error.slug().as_str(), "rift.core.revision_zero");
        assert!(!error.to_string().is_empty());
    }

    /// The syntax publication is the only publication a build carries, so the set holds
    /// one provider whatever the documents are.
    #[test]
    fn test_build_publishes_the_syntax_provider_alone() {
        let document = document();
        let semantics = WorkspaceSemantics::build([&document], 1, 3, None)
            .expect("semantics")
            .semantics;
        let syntax =
            rift_core::ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID).expect("provider identity");
        assert!(semantics.graph().publications().provider(&syntax).is_some());
        assert_eq!(semantics.graph().publications().provider_count(), 1);
    }

    /// The bound is the whole publication's, so the documents that fit are published and
    /// the rest are named. A build that refused the set outright would leave the caller
    /// with no index at all.
    #[test]
    fn test_documents_past_the_declaration_bound_are_named_and_the_rest_publish() {
        let first = declaring("src/first.rs", 3);
        let second = declaring("src/second.rs", 3);
        let third = declaring("src/third.rs", 3);
        let built = WorkspaceSemantics::build([&first, &second, &third], 4, 11, None)
            .expect("the publication keeps the documents that fit");
        assert_eq!(
            built
                .beyond_declaration_bound
                .iter()
                .map(ProjectPath::as_str)
                .collect::<Vec<_>>(),
            ["src/second.rs", "src/third.rs"],
            "the pass stops at the first document that does not fit"
        );
        assert_eq!(built.semantics.graph().records().len(), 3);
    }

    /// A build under the bound names nothing, so the index never leaves a file out for a
    /// bound it did not cross.
    #[test]
    fn test_a_build_within_the_declaration_bound_names_no_document() {
        let document = declaring("src/first.rs", 3);
        let built = WorkspaceSemantics::build([&document], 3, 5, None).expect("semantics");
        assert!(built.beyond_declaration_bound.is_empty());
        assert_eq!(built.semantics.graph().records().len(), 3);
    }

    #[test]
    fn test_zero_declaration_bound_is_a_typed_failure() {
        let error = publication_limits(0).expect_err("a zero bound is refused");
        assert_eq!(
            error.slug().as_str(),
            "rift.provider.publication_zero_limit"
        );
        assert!(!error.to_string().is_empty());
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
