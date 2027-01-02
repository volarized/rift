use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::{Arc, Weak};

use rift_error::{RiftError, errors};
use rift_provider::NormalizedGraph;
use rift_syntax::DocumentPlacement;

use crate::analyzer::module::typescript::{manifest_dependents, states_no_configuration};
use crate::analyzer::module::{
    CapturedModules, CargoManifests, HeldModules, PreparedModule, PythonModuleCache,
    RustModuleCache, SelectedFile, TypeScriptModuleCache, placed_aliases, prepare_captured_context,
};
use crate::static_resolution::{
    CapturedRows, ProjectSymbolOrdinals, StaticReplaySource, StaticSource, each_position,
};
use crate::{IndexedFile, ModulePlacementInput};

use super::{BuiltSemantics, PlacedFacts, PreparedSemantics, UsageOrders, WorkspaceSemantics};

/// Input witness and provider ordinals for one completely admitted file.
#[derive(Debug)]
struct AdmittedSource {
    facts: Weak<rift_syntax::SyntaxFacts>,
    /// The same facts with the declarations macros make in the file, when they make any.
    generated: Option<Arc<rift_syntax::SyntaxFacts>>,
    placement: Arc<DocumentPlacement>,
    rows: Range<usize>,
    primary: Option<ProjectSymbolOrdinals>,
    carried: bool,
    /// Another placement holds a declaration range in this unit.
    alias_target: bool,
}

impl AdmittedSource {
    /// The facts held for the declarations macros make in `document`, when its syntax is the
    /// same and `facts` states the same declarations. A file keeps one object for them, by
    /// which the next publication knows that it did not change.
    fn generated_as(
        &self,
        document: &IndexedFile,
        facts: &rift_syntax::SyntaxFacts,
    ) -> Option<&Arc<rift_syntax::SyntaxFacts>> {
        self.generated.as_ref().filter(|held| {
            std::ptr::eq(self.facts.as_ptr(), document.syntax_facts().as_ref())
                && held.symbols() == facts.symbols()
        })
    }
}

#[derive(Debug, Default)]
pub(super) struct AdmittedSources {
    owner: Option<rift_protocol::identity::SymbolNamespace>,
    syntax: Option<rift_syntax::SyntaxLimits>,
    files: BTreeMap<rift_core::ProjectPath, AdmittedSource>,
    /// The module of each Rust unit several crates or module paths reach, at the placement
    /// its own occurrences were resolved in.
    pub(super) resolved_modules:
        BTreeMap<rift_core::SourceUnitId, rift_protocol::identity::SymbolAddress>,
}

impl AdmittedSources {
    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (owner, tracker) = get_size2::GetSize::get_heap_size_with_tracker(&self.owner, tracker);
        let (files, tracker) =
            rift_protocol::retained_map_material(&self.files, tracker, |source, tracker| {
                let (placement, mut tracker) = rift_protocol::retained_arc_material(
                    &source.placement,
                    tracker,
                    DocumentPlacement::retained_heap,
                );
                let released = if source.facts.strong_count() == 0
                    && tracker.track(source.facts.as_ptr().cast::<()>())
                {
                    std::mem::size_of::<rift_syntax::SyntaxFacts>()
                        + 2 * std::mem::size_of::<usize>()
                } else {
                    0
                };
                let (primary, tracker) = match &source.primary {
                    Some(primary) => primary.retained_heap(tracker),
                    None => (0, tracker),
                };
                let (generated, tracker) = match &source.generated {
                    Some(generated) => rift_protocol::retained_arc_material(
                        generated,
                        tracker,
                        get_size2::GetSize::get_heap_size_with_tracker,
                    ),
                    None => (0, tracker),
                };
                (
                    primary
                        .saturating_add(placement)
                        .saturating_add(released)
                        .saturating_add(generated),
                    tracker,
                )
            });
        let (modules, tracker) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.resolved_modules, tracker);
        (owner.saturating_add(files).saturating_add(modules), tracker)
    }

    fn document_anchors(
        &self,
        owner: &rift_protocol::identity::SymbolNamespace,
        file: &SelectedFile<'_>,
        limits: rift_syntax::SyntaxLimits,
    ) -> Option<Arc<DocumentPlacement>> {
        // Malformed declarations were checked under the limits of this preparation.
        if self.syntax != Some(limits) || self.owner.as_ref() != Some(owner) {
            return None;
        }
        let held = self.files.get(file.path)?;
        if !std::ptr::eq(held.facts.as_ptr(), file.syntax) {
            return None;
        }
        Some(Arc::clone(&held.placement))
    }
}

type HeldAdmission<'a> = (
    &'a BTreeMap<rift_core::ProjectPath, AdmittedSource>,
    &'a rift_provider::ProviderPublication,
    (rift_core::SourceRevision, rift_core::TreeRevision),
);

/// The source `sources` admitted for `document`, when its facts and its place are as they
/// were.
fn admitted_alike<'a>(
    sources: &'a BTreeMap<rift_core::ProjectPath, AdmittedSource>,
    document: &IndexedFile,
    placed: &PlacedFacts<'_>,
) -> Option<&'a AdmittedSource> {
    sources.get(placed.path).filter(|source| {
        std::ptr::eq(
            placed.facts,
            document_facts(document, source.generated.as_ref()),
        ) && std::ptr::eq(source.facts.as_ptr(), document.syntax_facts().as_ref())
            && *source.placement == placed.placement
    })
}

fn reuse_captured_source<'a>(
    (sources, publication, revision): HeldAdmission<'a>,
    document: &IndexedFile,
    placed: &PlacedFacts<'_>,
    builder: &mut rift_syntax::SyntaxPublicationBuilder,
) -> Option<&'a AdmittedSource> {
    let source = admitted_alike(sources, document, placed)?;
    builder
        .add_unchanged_source(
            publication,
            source.rows.clone(),
            placed.placement.unit(),
            revision,
        )
        .then_some(source)
}

#[derive(Debug)]
struct SourceAdmission {
    rows: Range<usize>,
    held: Option<Arc<DocumentPlacement>>,
    /// Whether the rows are those another build over the same facts admitted. They count as
    /// changed: the publication this one follows does not hold them.
    prepared: bool,
    primary: Option<ProjectSymbolOrdinals>,
}

impl SourceAdmission {
    /// Admits `document` with the rows `held`, the publication this one follows, has for it,
    /// else with those of `prepared`, else with rows built from its facts.
    fn prepare(
        placed: &PlacedFacts<'_>,
        document: &IndexedFile,
        (held, prepared): (Option<HeldAdmission<'_>>, Option<HeldAdmission<'_>>),
        builder: &mut rift_syntax::SyntaxPublicationBuilder,
    ) -> Result<Self, RiftError> {
        let start = builder.admitted_len();
        if let Some(source) =
            held.and_then(|prior| reuse_captured_source(prior, document, placed, builder))
        {
            return Ok(Self {
                rows: start..builder.admitted_len(),
                held: Some(Arc::clone(&source.placement)),
                prepared: false,
                primary: source.primary.clone(),
            });
        }
        if let Some((sources, publication, revision)) = prepared
            && let Some(source) = admitted_alike(sources, document, placed)
            && builder.add_shared_source(
                publication,
                source.rows.clone(),
                placed.placement.unit(),
                revision,
            )
        {
            return Ok(Self {
                rows: start..builder.admitted_len(),
                held: None,
                prepared: true,
                primary: source.primary.clone(),
            });
        }
        builder.add_facts_placed(placed.facts, &placed.placement)?;
        let rows = start..builder.admitted_len();
        let primary = rows
            .len()
            .checked_sub(placed.placement.aliases_count())
            .filter(|_| std::ptr::eq(placed.facts, document.syntax()))
            .and_then(|count| ProjectSymbolOrdinals::project(placed.facts, count));
        Ok(Self {
            rows,
            held: None,
            prepared: false,
            primary,
        })
    }

    fn static_source<'a>(
        &'a self,
        document: &'a IndexedFile,
        placement: &'a Arc<DocumentPlacement>,
        publications: &'a rift_provider::PublicationSet,
    ) -> StaticSource<'a> {
        let captured = self.primary.as_ref().and_then(|primary| {
            CapturedRows::bind(
                publications,
                document.syntax(),
                placement,
                primary,
                self.rows.clone(),
            )
        });
        StaticSource {
            path: document.path(),
            source: document.source(),
            facts: document.syntax(),
            captured,
            placement,
            replay_facts: Some(document.syntax_facts()),
            replay_placement: Some(placement),
            replay_content: Some(document.source_content()),
            capture_identity: document.capture_identity(),
            identity: document.file_key().clone(),
        }
    }
}

/// Source and namespace evidence waiting beside an admitted project publication.
#[derive(Debug)]
pub struct PreparedProjectSemantics<'source> {
    prepared: PreparedSemantics,
    input: ModulePlacementInput<'source>,
    documents: Vec<&'source IndexedFile>,
    placements: Vec<DocumentPlacement>,
    /// The facts of each document whose module holds declarations a macro generates:
    /// its own facts with those declarations added.
    generated: Vec<Option<Arc<rift_syntax::SyntaxFacts>>>,
    /// The placements of each Rust source several crates or module paths reach, each
    /// with the index of its document.
    shared: Vec<(usize, DocumentPlacement)>,
    /// The rows of each placement in `shared`.
    shared_rows: Vec<Range<usize>>,
    admitted: Vec<SourceAdmission>,
    outside_modules: BTreeSet<rift_core::SourceUnitId>,
    rust_crates: BTreeMap<rift_core::SourceUnitId, String>,
    apart: RowsApart,
    binding_dependents: Arc<BTreeMap<String, BTreeSet<String>>>,
    typescript_resolution: Arc<crate::analyzer::module::typescript::ResolutionModes>,
    cargo_manifests: Arc<CargoManifests>,
    limited_exports: bool,
    rust_module_cache: Option<Arc<RustModuleCache>>,
    typescript_module_cache: Option<Arc<TypeScriptModuleCache>>,
    python_module_cache: Option<Arc<PythonModuleCache>>,
    placed_tree: Option<PlacedTree>,
    placed_context: Option<Arc<PlacedContext>>,
    #[cfg(test)]
    placed_files: usize,
    held_definitions: Option<HeldDefinitions>,
}

/// The definitions of a workspace, with the publications they belong to.
type HeldDefinitions = (
    Weak<rift_provider::PublicationSet>,
    Arc<super::owners::UnitDefinitions>,
);

/// What a build does with the uses its files state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StaticPass {
    /// It resolves them.
    Run,
    /// It leaves them to the build that lays these files over the rest of their tree. The
    /// result keeps what that build takes from it.
    Beneath,
    /// It leaves them to the publication that holds every source.
    Deferred,
}

impl PreparedProjectSemantics<'_> {
    /// Removes contribution refusals before the caller retries admission.
    pub fn take_refused_contributions(&mut self) -> Vec<(rift_core::ProjectPath, RiftError)> {
        std::mem::take(&mut self.prepared.refused_contributions)
    }

    /// Builds semantic adjacency for the admitted source inventory.
    ///
    /// # Errors
    ///
    /// Returns a typed error when graph validation fails.
    pub fn build(self, previous: Option<&NormalizedGraph>) -> Result<BuiltSemantics, RiftError> {
        self.build_with(previous, StaticPass::Run, None)
    }

    /// Builds with reusable per-file facts from a durable repository generation.
    /// The loader returns rows only under the supplied raw resolver context. Each returned
    /// artifact passes the same dependency and work checks as an in-memory result.
    ///
    /// # Errors
    /// Returns the same graph validation errors as [`Self::build`].
    pub fn build_with_replay(
        self,
        previous: Option<&NormalizedGraph>,
        artifacts: &StaticReplaySource<'_>,
    ) -> Result<BuiltSemantics, RiftError> {
        self.build_with(previous, StaticPass::Run, Some(artifacts))
    }

    /// Builds the declarations of the files that differ from a base, for the build that
    /// resolves the uses of the whole tree with this one as its module preparation.
    ///
    /// These files alone cannot answer a use that reaches the rest of the tree, so the
    /// result states no use. It holds the admitted sources, so that the next build takes
    /// their rows without admitting them again.
    ///
    /// # Errors
    ///
    /// Returns a typed error when graph validation fails.
    pub fn build_declarations(
        self,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        self.build_with(previous, StaticPass::Beneath, None)
    }

    /// Builds semantic adjacency for a source inventory that is still growing, leaving
    /// the static pass to the publication that holds every source.
    ///
    /// Static calls, references, and containment resolve across files, so a pass over a
    /// part of the sources answers for that part alone and is run again from nothing when
    /// the next sources arrive. The result holds no static occurrence and reports
    /// unavailable static call coverage for every unit.
    ///
    /// # Errors
    ///
    /// Returns a typed error when graph validation fails.
    pub fn build_deferring_static(
        self,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        self.build_with(previous, StaticPass::Deferred, None)
    }

    fn build_with(
        self,
        previous: Option<&NormalizedGraph>,
        pass: StaticPass,
        artifacts: Option<&StaticReplaySource<'_>>,
    ) -> Result<BuiltSemantics, RiftError> {
        let admitted_all = self.admitted_all();
        let placements = held_placements(self.placements, &self.admitted);
        let publications = Arc::clone(&self.prepared.publications);
        let sources = if admitted_all {
            self.documents
                .iter()
                .zip(&placements)
                .zip(&self.admitted)
                .zip(&self.generated)
                .map(|(((document, placement), admission), generated)| {
                    let source = admission.static_source(document, placement, &publications);
                    with_generated(source, generated.as_ref())
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let shared = if admitted_all {
            shared_sources(&self.documents, &self.generated, &self.shared)
        } else {
            Vec::new()
        };
        let typescript_resolution = self.typescript_resolution;
        let cargo_manifests = self.cargo_manifests;
        let input = self
            .input
            .with_cargo_manifests(&cargo_manifests)
            .with_typescript_resolution(&typescript_resolution);
        // Module placement already applied the target, even when calls are deferred.
        let inputs = (sources.as_slice(), shared.as_slice(), &input);
        let rust_target = super::selected_rust_target(inputs);
        let static_inputs = (pass == StaticPass::Run).then_some(inputs);
        let source_publication = self
            .held_definitions
            .as_ref()
            .map(|(held, _)| Weak::clone(held));
        let mut prepared = self.prepared;
        if pass != StaticPass::Deferred
            && admitted_all
            && let Some(definitions) = Self::known_definitions(self.held_definitions, previous)
        {
            prepared.definition_reuse = Some(super::owners::DefinitionReuse {
                previous: definitions,
                current: placements
                    .iter()
                    .zip(&self.admitted)
                    .map(|(placement, admission)| {
                        (
                            placement.unit().clone(),
                            (admission.rows.clone(), admission.held.is_some()),
                        )
                    })
                    .collect(),
                elsewhere: rows_elsewhere(&placements, &self.shared, self.shared_rows),
            });
        }
        let mut built =
            prepared.build_with_external(previous, None, static_inputs, rust_target, artifacts)?;
        if input.cancelled() {
            return errors::index::workspace_cancelled().fail();
        }
        built.semantics.outside_modules = self.outside_modules;
        built.semantics.rust_crates = self.rust_crates;
        built.semantics.apart = self.apart;
        built.semantics.binding_dependents = self.binding_dependents;
        built.semantics.typescript_resolution = Arc::clone(&typescript_resolution);
        built.semantics.cargo_manifests = Arc::clone(&cargo_manifests);
        built.semantics.rust_module_cache = self.rust_module_cache;
        built.semantics.typescript_module_cache = self.typescript_module_cache;
        built.semantics.python_module_cache = self.python_module_cache;
        built.semantics.placed_tree = self.placed_tree;
        built.semantics.placed_context = self.placed_context;
        #[cfg(test)]
        {
            built.semantics.placed_files = self.placed_files;
        }
        if pass == StaticPass::Deferred && admitted_all {
            built.semantics.defer_static_resolution(&sources);
        }
        if self.limited_exports {
            built.semantics.note_limited_exports();
        }
        let graph = &built.semantics.graph;
        let moved = source_publication
            .as_ref()
            .and_then(|held| graph.carried_units_from(held));
        trace_admission(graph, &self.admitted, moved.map_or(0, BTreeSet::len));
        if pass != StaticPass::Deferred && admitted_all {
            built.semantics.captured_sources.syntax = Some(self.input.syntax());
            built.semantics.captured_sources.owner = Some(self.input.namespace().clone());
            built.semantics.captured_sources.resolved_modules =
                resolved_modules(&placements, &self.shared);
            built.semantics.captured_sources.files = admitted_files(
                &self.documents,
                placements,
                self.admitted,
                self.generated,
                moved,
            );
        }
        Ok(built)
    }

    fn known_definitions(
        held: Option<HeldDefinitions>,
        previous: Option<&NormalizedGraph>,
    ) -> Option<Arc<super::owners::UnitDefinitions>> {
        let (publication, definitions) = held?;
        let previous = previous?;
        std::ptr::eq(publication.as_ptr(), previous.publications().as_ref()).then_some(definitions)
    }

    /// Whether every supplied document survived publication admission.
    #[must_use]
    pub fn admitted_all(&self) -> bool {
        self.admitted.len() == self.documents.len()
            && self.prepared.refused_contributions.is_empty()
    }
}

fn trace_admission(graph: &NormalizedGraph, admitted: &[SourceAdmission], moved: usize) {
    let (group_path, carried_records) = graph.group_work();
    let (carried_files, carried_rows) = admitted
        .iter()
        .filter(|admission| admission.held.is_some())
        .fold((0usize, 0usize), |(files, rows), admission| {
            (files + 1, rows + admission.rows.len())
        });
    rift_tracing::info!(
        component = "analysis",
        operation = "analysis.captured_admission",
        files = admitted.len(),
        carried_files,
        carried_rows,
        prepared_files = admitted
            .iter()
            .filter(|admission| admission.prepared)
            .count(),
        changed_membership_units = moved,
        rebound_rows = graph
            .publications()
            .publications()
            .map(rift_provider::ProviderPublication::rebound_source_rows)
            .sum::<usize>(),
        group_path,
        carried_records,
        records = graph.record_count(),
        "Admitted captured declarations"
    );
}

impl WorkspaceSemantics {
    /// The declarations of a placed file, including its crate root and macro items.
    #[must_use]
    pub fn placed_syntax<'a>(&'a self, file: &'a IndexedFile) -> &'a rift_syntax::SyntaxFacts {
        document_facts(
            file,
            self.captured_sources
                .files
                .get(file.path())
                .and_then(|held| held.generated.as_ref()),
        )
    }

    /// Whether the previous source's declarations and normalized identities are retained.
    #[must_use]
    pub fn carries_declaration_identities(&self, path: &rift_core::ProjectPath) -> bool {
        self.captured_sources
            .files
            .get(path)
            .is_some_and(|source| source.carried)
    }

    /// Builds project semantics from one captured namespace, source set, and metadata set.
    ///
    /// Module placement uses the supplied retained facts and captured source bytes.
    /// Physical units remain project units for both local and named local namespaces.
    ///
    /// # Errors
    /// Returns the existing input refusal for a namespace or source outside the captured context.
    pub fn build_captured_project_facts(
        input: ModulePlacementInput<'_>,
        documents: &[&IndexedFile],
        revision: u64,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        Self::prepare_captured_project_facts(input, documents, revision)?.build(previous)
    }

    /// Admits captured project declarations, including namespace aliases, before graph construction.
    ///
    /// # Errors
    /// Returns the existing input refusal for a namespace or source outside the captured context.
    pub fn prepare_captured_project_facts<'source>(
        input: ModulePlacementInput<'source>,
        documents: &[&'source IndexedFile],
        revision: u64,
    ) -> Result<PreparedProjectSemantics<'source>, RiftError> {
        Self::prepare_captured_project_facts_after(input, documents, revision, None)
    }

    /// The admitted sources of a previous captured workspace, with the publication and
    /// revisions that hold their rows.
    fn held_admission(&self) -> Option<HeldAdmission<'_>> {
        let publication = self.graph.publications().provider(&self.syntax_provider)?;
        Some((
            &self.captured_sources.files,
            publication,
            (self.graph.source_revision(), self.graph.tree_revision()),
        ))
    }

    /// The usages of this workspace and those of packages and runtimes, by what they name.
    fn usage_orders(&self) -> UsageOrders {
        UsageOrders {
            internal: Arc::clone(&self.static_occurrence_order),
            external: Arc::clone(&self.external_occurrence_order),
            lengths: (
                self.static_resolution.occurrences.len(),
                self.static_resolution.external.len(),
            ),
            boundaries: self.static_resolution.batch_boundaries(),
            files: Arc::clone(&self.static_use_files),
        }
    }

    /// The definitions of this workspace, with the publications they belong to.
    fn own_definitions(&self) -> HeldDefinitions {
        (
            Arc::downgrade(self.graph.publications()),
            Arc::clone(&self.definitions),
        )
    }

    /// The record of the static passes that the build of `input` follows. An overlay follows
    /// its own last build. Over another base that build proves nothing.
    fn replay_before(
        input: &ModulePlacementInput<'_>,
        previous: Option<&Self>,
    ) -> Option<Arc<super::StaticReplay>> {
        let own = input.overlaid().and_then(|overlaid| {
            let earlier = overlaid.earlier?.static_resolution.replay.as_ref()?;
            let base = overlaid.base.graph.publications();
            earlier.lies_over(base).then(|| Arc::clone(earlier))
        });
        own.or_else(|| previous?.static_resolution.replay.clone())
    }

    /// Prepares the module namespaces of one captured workspace from those the publication
    /// the input names holds, else `previous`, else the base of the tree. A file keeps what
    /// was prepared from it while its facts and its place are as they were. The ECMAScript
    /// files keep all of it when `kept` places them ([`Self::places_ecmascript_of`]).
    fn prepared_namespaces(
        input: &ModulePlacementInput<'_>,
        selected: &[SelectedFile<'_>],
        documents: &[&IndexedFile],
        (previous, kept): (Option<&Self>, Option<&Self>),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<CapturedModules, RiftError> {
        let base = input.tree().map(|tree| tree.base);
        let held = || {
            input
                .module_preparation()
                .into_iter()
                .chain(previous)
                .chain(base)
        };
        let rust = held()
            .filter_map(|prior| prior.rust_module_cache.as_ref())
            .collect::<Vec<_>>();
        rift_tracing::traced!(component = "analysis", operation = "analysis.namespace", {
            prepare_captured_context(
                input,
                selected,
                documents,
                &HeldModules {
                    rust: &rust,
                    typescript: held().find_map(|prior| prior.typescript_module_cache.as_deref()),
                    ecmascript_kept: kept,
                    python: held().find_map(|prior| prior.python_module_cache.as_deref()),
                    documents: &|file| {
                        held().find_map(|prior| {
                            prior.captured_sources.document_anchors(
                                input.namespace(),
                                file,
                                input.syntax(),
                            )
                        })
                    },
                },
                cancelled,
            )
        })
    }

    /// Whether this publication places every ECMAScript file of `tree`, with the names it
    /// publishes, where a preparation of `tree` would.
    ///
    /// That preparation reads these files, the package manifests and the compiler
    /// configurations, package paths, build paths and syntax limits. An added
    /// source must leave every path that affected the preparation unchanged.
    ///
    /// The caller has to leave a file whose declarations were refused out of `input` and out
    /// of `tree`: the files of all three are compared by their number and by their paths.
    fn places_ecmascript_of(
        &self,
        input: &ModulePlacementInput<'_>,
        tree: &[&IndexedFile],
    ) -> bool {
        let is_apart = |facts: &rift_syntax::SyntaxFacts| {
            rift_syntax::ShippedLanguage::of(facts.language())
                .is_some_and(|language| !language.is_ecmascript())
        };
        let sources = &self.captured_sources;
        let Some(cache) = &self.typescript_module_cache else {
            return false;
        };
        if sources.owner.as_ref() != Some(input.namespace())
            || input.files().len() != tree.len()
            || sources.files.len() > tree.len()
            || !self
                .placed_context
                .as_ref()
                .is_some_and(|context| context.is_of(input))
        {
            return false;
        }
        let mut previous = sources.files.iter().peekable();
        for document in tree {
            let path = document.path();
            if let Some((_, held)) = previous.next_if(|(old, _)| *old == path) {
                if std::ptr::eq(held.facts.as_ptr(), Arc::as_ptr(document.syntax_facts())) {
                    continue;
                }
                if !held.facts.upgrade().is_some_and(|facts| is_apart(&facts)) {
                    return false;
                }
            } else if !cache.independent_of_addition(path.as_str()) {
                return false;
            }
            if !states_no_configuration(path.as_str()) || !is_apart(document.syntax()) {
                return false;
            }
        }
        previous.next().is_none()
    }

    /// An earlier overlay placed the entire tree. Its own sources hold every
    /// placement that differed from the base, including re-exports. Adding a
    /// file changes the set of paths once, even when later edits keep it.
    fn places_overlay_ecmascript(&self, input: &ModulePlacementInput<'_>) -> bool {
        let (Some(placed), Some(tree)) = (&self.placed_tree, input.tree()) else {
            return false;
        };
        let base = tree.base;
        self.typescript_module_cache.is_some()
            && self.captured_sources.owner.as_ref() == Some(input.namespace())
            && std::ptr::eq(placed.base.as_ptr(), Arc::as_ptr(base.graph.publications()))
            && placed.files.len() == tree.documents.len()
            && input.files().len() == tree.documents.len()
            && placed.context.is_of(input)
            && placed
                .files
                .iter()
                .zip(tree.documents)
                .all(|((path, _, facts), file)| {
                    if path != file.path() {
                        return false;
                    }
                    let same = std::ptr::eq(facts.as_ptr(), Arc::as_ptr(file.syntax_facts()));
                    if keeps_placement(file, true) {
                        return same
                            && (self.captured_sources.files.contains_key(path)
                                || (!self.apart.holds(path)
                                    && base.captured_sources.files.contains_key(path)));
                    }
                    let apart = |facts: &rift_syntax::SyntaxFacts| {
                        rift_syntax::ShippedLanguage::of(facts.language())
                            .is_some_and(|language| !language.is_ecmascript())
                    };
                    same || states_no_configuration(path.as_str())
                        && apart(file.syntax())
                        && facts.upgrade().is_some_and(|old| apart(&old))
                })
    }

    /// What this publication prepared of the ECMAScript files of `documents`, whose names stay
    /// with the placements it holds ([`Self::places_ecmascript_of`]).
    pub(crate) fn kept_ecmascript(
        &self,
        documents: &[&IndexedFile],
    ) -> (PreparedModule, Option<Arc<TypeScriptModuleCache>>) {
        let prepared = PreparedModule {
            binding_dependents: manifest_dependents(&self.binding_dependents, documents),
            ..PreparedModule::default()
        };
        (prepared, self.typescript_module_cache.clone())
    }

    /// Prepares the module namespaces of the tree of `input` and places `documents` in them.
    fn placed_modules(
        input: &ModulePlacementInput<'_>,
        documents: &[&IndexedFile],
        previous: Option<&Self>,
        placed_before: Option<&Self>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlacedModules, RiftError> {
        let tree = input.tree().map_or(documents, |tree| tree.documents);
        let kept = previous
            .filter(|prior| prior.places_overlay_ecmascript(input))
            .or_else(|| placed_before.filter(|before| before.places_ecmascript_of(input, tree)));
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.ecmascript_placements",
            kept = kept.is_some(),
            "ECMAScript placements decided"
        );
        let before = (previous, placed_before);
        let placed = Self::placed_modules_keeping(input, documents, before, kept, cancelled)?;
        #[cfg(test)]
        if kept.is_some() {
            let whole = Self::placed_modules_keeping(input, documents, before, None, cancelled)?;
            placed.assert_same(&whole);
        }
        Ok(placed)
    }

    /// [`Self::placed_modules`], whose ECMAScript files keep the placements of `kept`.
    fn placed_modules_keeping(
        input: &ModulePlacementInput<'_>,
        documents: &[&IndexedFile],
        (previous, placed_before): (Option<&Self>, Option<&Self>),
        kept: Option<&Self>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlacedModules, RiftError> {
        // Without a tree the documents are the whole of it.
        let tree = input.tree().map_or(documents, |tree| tree.documents);
        let selected = selected_sources(input, tree)?;
        let CapturedModules {
            prepared: mut namespace,
            rust,
            typescript,
            python,
        } = crate::ResolutionBudget::current().checked(|| {
            Self::prepared_namespaces(input, &selected, tree, (previous, kept), cancelled)
        })??;
        let prior_sources = placed_before
            .map(|previous| &previous.captured_sources)
            .filter(|sources| sources.owner.as_ref() == Some(input.namespace()));
        // A file the overlay holds has other facts than in the base. What was made for it is
        // held by the build of the overlay's own files, this one's or the last one's.
        let own_sources = input
            .module_preparation()
            .or(previous)
            .map(|prior| &prior.captured_sources)
            .filter(|sources| sources.owner.as_ref() == Some(input.namespace()));
        let rows = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.project_placements",
            {
                project_placements(
                    input,
                    (documents, tree),
                    &selected,
                    &mut namespace,
                    crate::static_resolution::ReexportCapture {
                        documents: tree,
                        previous: placed_before
                            .and_then(|prior| prior.static_resolution.replay.as_deref()),
                        namespace: typescript.as_deref(),
                        kept: kept.is_some(),
                    },
                    (
                        prior_sources,
                        own_sources,
                        kept.map(|held| &held.captured_sources),
                    ),
                )
            }
        )?;
        Ok(PlacedModules {
            limited_exports: namespace.limited_exports,
            rows,
            binding_dependents: namespace.binding_dependents,
            rust,
            typescript,
            python,
        })
    }

    /// Admits current project declarations using unchanged syntax and placement from a
    /// previous captured workspace when available.
    ///
    /// # Errors
    /// Returns the same context, placement and publication errors as fresh admission.
    pub fn prepare_captured_project_facts_after<'source>(
        input: ModulePlacementInput<'source>,
        documents: &[&'source IndexedFile],
        revision: u64,
        previous: Option<&Self>,
    ) -> Result<PreparedProjectSemantics<'source>, RiftError> {
        Self::prepare_captured_project_facts_cancellable(
            input,
            documents,
            revision,
            previous,
            &|| input.cancelled(),
        )
    }

    /// Prepares a captured project, checking cancellation while placing file declarations.
    ///
    /// # Errors
    /// Returns a cancelled workspace or the admission errors of [`Self::prepare_captured_project_facts_after`].
    pub fn prepare_captured_project_facts_cancellable<'source>(
        input: ModulePlacementInput<'source>,
        documents: &[&'source IndexedFile],
        revision: u64,
        previous: Option<&Self>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PreparedProjectSemantics<'source>, RiftError> {
        Self::prepare_placed(&input, documents, revision, previous, None, cancelled)
    }

    /// An exact captured source, or a directory containing a captured source.
    /// No match leaves the caller to consult its other path observations.
    pub(crate) fn held_source_at(&self, path: &str) -> Option<bool> {
        use std::ops::Bound;
        let files = &self.captured_sources.files;
        if files.contains_key(path) {
            return Some(true);
        }
        let prefix = format!("{path}/");
        let (below, _) = files
            .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
            .next()?;
        below.as_str().starts_with(&prefix).then_some(false)
    }

    /// Whether a selected file can supply manifest or compiler configuration.
    #[must_use]
    pub fn configuration_source(path: &rift_core::ProjectPath) -> bool {
        !states_no_configuration(path.as_str())
    }

    /// Reuse a complete placement when the same files occupy the same paths
    /// and only function bodies or the internals of Python modules changed.
    /// The caller supplies every replacement pair and the unchanged metadata.
    ///
    /// # Errors
    /// Returns the admission errors of a fresh publication.
    pub fn prepare_leaf_edits<'source>(
        &'source self,
        input: ModulePlacementInput<'source>,
        documents: &[&'source IndexedFile],
        replacements: &[(&IndexedFile, &IndexedFile)],
        revision: u64,
        previous: Option<&Self>,
    ) -> Result<Option<PreparedProjectSemantics<'source>>, RiftError> {
        if self.captured_sources.owner.as_ref() != Some(input.namespace())
            || !self
                .placed_context
                .as_ref()
                .is_some_and(|context| context.is_of(&input))
            || self.captured_sources.files.len() != input.files().len() + input.shared_sources()
            || self
                .rust_module_cache
                .as_ref()
                .is_some_and(|rust| !rust.shared_modules().is_empty())
            || !replacements
                .iter()
                .all(|&(old, now)| self.keeps_module(&input, old, now))
        {
            return Ok(None);
        }
        let Some(modules) = PlacedModules::from_held(self, self, documents, true) else {
            return Ok(None);
        };
        Self::prepare_placed(
            &input.with_shared_tree(self),
            documents,
            revision,
            previous,
            Some((self, modules)),
            &|| input.cancelled(),
        )
        .map(Some)
    }

    fn keeps_module(
        &self,
        input: &ModulePlacementInput<'_>,
        old: &IndexedFile,
        now: &IndexedFile,
    ) -> bool {
        use rift_syntax::ShippedLanguage;
        let Some(held) = self.captured_sources.files.get(old.path()) else {
            return false;
        };
        if old.path() != now.path()
            || !std::ptr::eq(held.facts.as_ptr(), old.syntax())
            || held.generated.is_some()
            || held.alias_target
            || !held.placement.aliases().is_empty()
            || held.placement.shared_scoped_identity_anchors().is_some()
            || Self::configuration_source(old.path())
            || old.syntax().language() != now.syntax().language()
        {
            return false;
        }
        match ShippedLanguage::of(now.syntax().language()) {
            Some(ShippedLanguage::Rust) => crate::source::body_edit(
                (old.syntax_facts(), old.source()),
                (now.syntax(), now.source()),
            )
            .is_some(),
            Some(ShippedLanguage::Python) => {
                self.python_module_cache.as_ref().is_some_and(|cache| {
                    cache.unchanged_module(
                        input,
                        &SelectedFile {
                            path: now.path(),
                            syntax: now.syntax(),
                            source: now.source(),
                            identity: now.file_key().clone(),
                        },
                    )
                })
            }
            // The body shift can introduce a local binding. Its canonical
            // address belongs in the declaration map before resolution.
            Some(language) if language.is_ecmascript() => {
                crate::analyzer::module::typescript::declares_the_same_names(
                    old.syntax(),
                    now.syntax(),
                ) && old
                    .syntax()
                    .ecmascript_body_edit(old.source(), now.syntax(), now.source())
                    .is_some()
            }
            _ => false,
        }
    }

    fn prepare_placed<'source>(
        input: &ModulePlacementInput<'source>,
        documents: &[&'source IndexedFile],
        revision: u64,
        previous: Option<&Self>,
        retained: Option<(&Self, PlacedModules)>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PreparedProjectSemantics<'source>, RiftError> {
        if !input.namespace().is_local() {
            return errors::analysis::package_input_identity_invalid().fail();
        }
        if cancelled() {
            return errors::index::workspace_cancelled().fail();
        }
        // The base states most files of a tree, and `previous` those of the build alone.
        let placed_before = retained
            .as_ref()
            .map(|(base, _)| *base)
            .or_else(|| input.tree().map(|tree| tree.base))
            .or(previous);
        let held_context = placed_before.and_then(|before| before.placed_context.as_ref());
        let placed_context = PlacedContext::of(input, held_context);
        let prior = input.module_preparation().or(previous).or(placed_before);
        let typescript_resolution = Self::typescript_resolution(input, documents, prior);
        let cargo_manifests =
            CargoManifests::updated(prior.map(|prior| &prior.cargo_manifests), input);
        let placed_already =
            PlacedModules::reuse(input, documents, retained.map(|(_, modules)| modules));
        let modules = match placed_already {
            Some(modules) => modules,
            None => Self::placed_modules(
                &input
                    .with_cargo_manifests(&cargo_manifests)
                    .with_typescript_resolution(&typescript_resolution),
                documents,
                previous,
                placed_before,
                cancelled,
            )?,
        };
        let rows = modules.rows;
        let placed = placed_facts(documents, &rows.generated, rows.placements, &rows.shared);
        let held = previous.and_then(Self::held_admission);
        // The build of an overlay's own files, when this one lays them over the base.
        let earlier = input.module_preparation().and_then(Self::held_admission);
        let mut admitted = Vec::with_capacity(documents.len());
        let mut shared_rows = Vec::with_capacity(rows.shared.len());
        let mut prepared = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.prepare_captured_publication",
            {
                Self::prepare_facts_with(
                    &placed,
                    revision,
                    true,
                    held.map(|(_, publication, _)| publication),
                    |index, placed, builder| {
                        if cancelled() {
                            return errors::index::workspace_cancelled().fail();
                        }
                        // The placements past the documents are the other module paths
                        // of shared Rust sources: declarations without an admission.
                        let Some(document) = documents.get(index) else {
                            let start = builder.admitted_len();
                            builder.add_facts_placed(placed.facts, &placed.placement)?;
                            shared_rows.push(start..builder.admitted_len());
                            return Ok(());
                        };
                        admitted.push(SourceAdmission::prepare(
                            placed,
                            document,
                            (held, earlier),
                            builder,
                        )?);
                        Ok(())
                    },
                )
            }
        )?;
        prepared.previous_usages = previous.map(Self::usage_orders);
        prepared.previous_static = Self::replay_before(input, previous);
        let placements = placed
            .into_iter()
            .take(documents.len())
            .map(|placed| placed.placement)
            .collect();
        Ok(PreparedProjectSemantics {
            prepared,
            input: *input,
            documents: documents.to_vec(),
            placements,
            generated: rows.generated,
            shared: rows.shared,
            shared_rows,
            admitted,
            outside_modules: rows.outside_modules,
            rust_crates: rows.rust_crates,
            apart: rows.apart,
            #[cfg(test)]
            placed_files: rows.placed_files,
            binding_dependents: modules.binding_dependents,
            typescript_resolution,
            cargo_manifests,
            limited_exports: modules.limited_exports,
            rust_module_cache: modules.rust,
            typescript_module_cache: modules.typescript,
            python_module_cache: modules.python,
            placed_tree: PlacedTree::of(input, placed_context.as_ref()),
            placed_context,
            held_definitions: previous.map(Self::own_definitions),
        })
    }
    fn typescript_resolution(
        input: &ModulePlacementInput<'_>,
        documents: &[&IndexedFile],
        prior: Option<&Self>,
    ) -> Arc<crate::analyzer::module::typescript::ResolutionModes> {
        let typescript_resolution =
            crate::analyzer::module::typescript::ResolutionModes::publication(
                input,
                prior
                    .filter(|prior| {
                        prior.captured_sources.owner.as_ref() == Some(input.namespace())
                    })
                    .map(|prior| &prior.typescript_resolution),
            );
        crate::analyzer::module::typescript::ResolutionModes::with_program_files(
            typescript_resolution,
            input,
            input.tree().map_or(documents, |tree| tree.documents),
            prior.map(|prior| &prior.typescript_resolution),
        )
    }
}

/// The placement of each document: the one held before when it is as it was.
fn held_placements(
    placements: Vec<DocumentPlacement>,
    admitted: &[SourceAdmission],
) -> Vec<Arc<DocumentPlacement>> {
    let held = admitted.iter().map(|admission| admission.held.as_ref());
    placements
        .into_iter()
        .zip(held)
        .map(|(placement, held)| held.map_or_else(|| Arc::new(placement), Arc::clone))
        .collect()
}

/// Each document of a publication as the next build finds it. The units in `moved` have
/// other rows than the publication the build followed; `None` when it followed none.
fn admitted_files(
    documents: &[&IndexedFile],
    placements: Vec<Arc<DocumentPlacement>>,
    admitted: Vec<SourceAdmission>,
    generated: Vec<Option<Arc<rift_syntax::SyntaxFacts>>>,
    moved: Option<&BTreeSet<rift_core::SourceUnitId>>,
) -> BTreeMap<rift_core::ProjectPath, AdmittedSource> {
    // An edit inside a body can move the target of an unchanged re-export.
    // Mark those units at admission so a leaf edit can check one file.
    let targets = placements
        .iter()
        .flat_map(|placement| placement.aliases())
        .filter_map(|alias| Some(alias.target_source.as_ref()?.unit().clone()))
        .collect::<BTreeSet<_>>();
    documents
        .iter()
        .zip(placements)
        .zip(admitted)
        .zip(generated)
        .map(|(((document, placement), admission), generated)| {
            let source = AdmittedSource {
                facts: Arc::downgrade(document.syntax_facts()),
                generated,
                alias_target: targets.contains(placement.unit()),
                carried: admission.held.is_some()
                    && moved.is_some_and(|units| !units.contains(placement.unit())),
                placement,
                primary: admission.primary,
                rows: admission.rows,
            };
            (document.path().clone(), source)
        })
        .collect()
}

/// The rows of each shared Rust unit at its other placements.
fn rows_elsewhere(
    placements: &[Arc<DocumentPlacement>],
    shared: &[(usize, DocumentPlacement)],
    rows: Vec<Range<usize>>,
) -> BTreeMap<rift_core::SourceUnitId, Vec<Range<usize>>> {
    let mut elsewhere = BTreeMap::<_, Vec<_>>::new();
    for ((index, _), rows) in shared.iter().zip(rows) {
        let unit = placements[*index].unit().clone();
        elsewhere.entry(unit).or_default().push(rows);
    }
    elsewhere
}

/// The module of each shared Rust unit at the placement of its document, where its own
/// occurrences are resolved.
fn resolved_modules(
    placements: &[Arc<DocumentPlacement>],
    shared: &[(usize, DocumentPlacement)],
) -> BTreeMap<rift_core::SourceUnitId, rift_protocol::identity::SymbolAddress> {
    shared
        .iter()
        .filter_map(|(index, _)| {
            let placement = &placements[*index];
            Some((placement.unit().clone(), placement.module()?.clone()))
        })
        .collect()
}

/// The facts of a document, with the declarations macros generate in it when it has any.
fn document_facts<'a>(
    document: &'a IndexedFile,
    generated: Option<&'a Arc<rift_syntax::SyntaxFacts>>,
) -> &'a rift_syntax::SyntaxFacts {
    generated.map_or_else(|| document.syntax(), |facts| facts.as_ref())
}

/// `source` reading the facts that hold the declarations macros generate in its file.
fn with_generated<'a>(
    source: StaticSource<'a>,
    generated: Option<&'a Arc<rift_syntax::SyntaxFacts>>,
) -> StaticSource<'a> {
    match generated {
        Some(facts) => StaticSource {
            facts,
            replay_facts: Some(facts),
            ..source
        },
        None => source,
    }
}

/// The static sources of shared Rust sources at their other module paths.
fn shared_sources<'a>(
    documents: &'a [&'a IndexedFile],
    generated: &'a [Option<Arc<rift_syntax::SyntaxFacts>>],
    shared: &'a [(usize, DocumentPlacement)],
) -> Vec<StaticSource<'a>> {
    shared
        .iter()
        .map(|(index, placement)| {
            let document = documents[*index];
            StaticSource {
                path: document.path(),
                source: document.source(),
                facts: document_facts(document, generated[*index].as_ref()),
                captured: None,
                placement,
                replay_facts: None,
                replay_placement: None,
                replay_content: None,
                capture_identity: None,
                identity: document.file_key().clone(),
            }
        })
        .collect()
}

/// The placed facts of each document, then those of shared Rust sources at their other
/// module paths. The source unit has no single module owner there; only its declarations
/// do.
fn placed_facts<'a>(
    documents: &'a [&'a IndexedFile],
    generated: &'a [Option<Arc<rift_syntax::SyntaxFacts>>],
    placements: Vec<DocumentPlacement>,
    shared: &[(usize, DocumentPlacement)],
) -> Vec<PlacedFacts<'a>> {
    let placed = |index: usize, placement| PlacedFacts {
        facts: document_facts(documents[index], generated[index].as_ref()),
        path: documents[index].path(),
        placement,
    };
    placements
        .into_iter()
        .enumerate()
        .map(|(index, placement)| placed(index, placement))
        .chain(
            shared
                .iter()
                .map(|(index, placement)| placed(*index, placement.clone().with_module(None))),
        )
        .collect()
}

/// Whether `document` has all of the placement held before: an ECMAScript file, when these
/// files are `kept`.
fn keeps_placement(document: &IndexedFile, kept: bool) -> bool {
    let language = document.syntax().language();
    kept && rift_syntax::ShippedLanguage::of(language)
        .is_some_and(rift_syntax::ShippedLanguage::is_ecmascript)
}

/// The files of `tree` at their paths alone, from their placement before where there is one.
/// The ECMAScript files have all of that placement when they are `kept`.
#[rift_tracing::timed("analysis.physical_placements", component = "analysis")]
fn physical_placements(
    tree: &[&IndexedFile],
    previous: Option<&AdmittedSources>,
    kept: Option<&AdmittedSources>,
) -> Result<Vec<DocumentPlacement>, RiftError> {
    tree.iter()
        .map(|document| {
            let shared = previous.and_then(|prior| prior.files.get(document.path()));
            let reuse = keeps_placement(document, kept.is_some());
            let prior = if reuse {
                kept.and_then(|held| held.files.get(document.path()))
                    .or(shared)
            } else {
                shared
            };
            match prior {
                Some(prior) if reuse => Ok(prior.placement.as_ref().clone()),
                Some(prior) => Ok(prior.placement.physical_source()),
                None => DocumentPlacement::project_path(document.path()),
            }
        })
        .collect()
}

/// The `physical` placements of `tree` with the names, the modules and the `aliases` that
/// `namespace` prepared, which they take out of it. A `kept` ECMAScript file has its own.
#[rift_tracing::timed("analysis.placed_names", component = "analysis")]
fn placed_names(
    tree: &[&IndexedFile],
    physical: Vec<DocumentPlacement>,
    namespace: &mut crate::analyzer::module::PreparedModule,
    mut aliases: BTreeMap<String, Vec<rift_syntax::PlacedAlias>>,
    kept: bool,
) -> Vec<DocumentPlacement> {
    physical
        .into_iter()
        .zip(tree)
        .map(|(placement, document)| {
            if keeps_placement(document, kept) {
                return placement;
            }
            let path = document.path().as_str();
            placement
                .with_shared_identity_anchors(
                    namespace.anchors.remove(path),
                    namespace.scoped_anchors.remove(path),
                )
                .with_module(namespace.rust_modules.remove(path))
                .with_rust_package(namespace.rust_packages.get(path).cloned())
                .with_rust_replaced_scopes(
                    namespace
                        .rust_replaced_scopes
                        .get(path)
                        .map(rift_syntax::RustReplacedScopes::inherited)
                        .unwrap_or_default(),
                )
                .with_logical_declarations(namespace.mappings.remove(path).unwrap_or_default())
                .with_aliases(aliases.remove(path).unwrap_or_default())
        })
        .collect()
}

/// Places `documents` with what `namespace` prepared over the `tree` they are a part of.
///
/// `previous` is what the tree was placed in before, the base for an overlay. `own` is the
/// last build of these documents: a file neither changed keeps the facts made for it.
fn project_placements(
    input: &ModulePlacementInput<'_>,
    (documents, tree): (&[&IndexedFile], &[&IndexedFile]),
    selected: &[SelectedFile<'_>],
    namespace: &mut crate::analyzer::module::PreparedModule,
    capture: crate::static_resolution::ReexportCapture<'_>,
    (previous, own, retained): (
        Option<&AdmittedSources>,
        Option<&AdmittedSources>,
        Option<&AdmittedSources>,
    ),
) -> Result<ProjectPlacements, RiftError> {
    let invalid = || errors::analysis::package_input_identity_invalid().error();
    let kept = capture.kept;
    let physical = physical_placements(tree, previous, retained)?;
    let aliases = placed_aliases(
        input,
        namespace,
        selected,
        &physical.iter().collect::<Vec<_>>(),
        Some(capture),
        invalid,
    )?;
    for (path, root) in &namespace.rust_package_roots {
        if let Some(anchors) = namespace.anchors.get_mut(path) {
            Arc::make_mut(anchors).insert(".".to_owned(), root.clone());
        }
    }
    let mut placements = placed_names(tree, physical, namespace, aliases, kept);
    let apart = input.tree().map_or_else(RowsApart::default, |held| {
        RowsApart::of((tree, &placements), namespace, (held.base, previous))
    });
    if documents.len() != tree.len() {
        placements = documents
            .iter()
            .map(|document| {
                tree.binary_search_by(|held| held.path().cmp(document.path()))
                    .map(|position| placements[position].clone())
                    .map_err(|_| invalid())
            })
            .collect::<Result<Vec<_>, RiftError>>()?;
    }
    let mut outside_modules = BTreeSet::new();
    let mut rust_crates = BTreeMap::new();
    let mut shared = Vec::new();
    let mut generated = Vec::with_capacity(documents.len());
    for (index, (placement, document)) in placements.iter().zip(documents).enumerate() {
        let path = document.path().as_str();
        let items = namespace.rust_macro_items.remove(path);
        let root = namespace.rust_package_roots.get(path).and_then(|root| {
            let name = root.qualified_path().into_iter().next()?;
            document
                .syntax()
                .clone()
                .with_rust_library_root(&name, document.syntax_source())
        });
        let facts = match items {
            Some(items) => Some(
                root.unwrap_or_else(|| document.syntax().clone())
                    .with_rust_macro_items(items),
            ),
            None => root,
        };
        generated.push(facts.map(|facts| {
            let held = previous.into_iter().chain(own);
            held.filter_map(|prior| prior.files.get(document.path()))
                .find_map(|held| held.generated_as(document, &facts))
                .map_or_else(|| Arc::new(facts), Arc::clone)
        }));
        shared.extend(
            namespace
                .shared_rust_modules
                .remove(path)
                .into_iter()
                .flatten()
                .map(|module| (index, module.placement(placement))),
        );
        if namespace.outside_modules.contains(path) {
            outside_modules.insert(placement.unit().clone());
        }
        if let Some(name) = namespace.rust_crates.remove(path) {
            rust_crates.insert(placement.unit().clone(), name);
        }
    }
    Ok(ProjectPlacements {
        placements,
        shared,
        generated,
        outside_modules,
        rust_crates,
        apart,
        #[cfg(test)]
        placed_files: tree.len(),
    })
}

/// The files of a tree whose rows its base does not hold as the tree has them. The rows of a
/// file follow other files too: the names it publishes of another one, the type an
/// implementation is for, the declarations a macro makes in it.
#[derive(Debug, Default)]
pub(super) struct RowsApart {
    /// The files whose declarations or module differ, those the base does not hold included.
    pub(super) placed: BTreeSet<rift_core::ProjectPath>,
    /// The other files that publish another set of names.
    pub(super) published: BTreeSet<rift_core::ProjectPath>,
}

impl RowsApart {
    fn holds(&self, path: &rift_core::ProjectPath) -> bool {
        self.placed.contains(path) || self.published.contains(path)
    }

    /// Compares `placements`, those of the files of `tree`, with the ones `base` holds in
    /// `previous`.
    ///
    /// A file no edit reaches keeps the anchors prepared for the base, which are then one
    /// allocation and equal without a look at them. A file whose declarations stay where
    /// they are is apart too when another crate, or none, answers for its coverage: a target
    /// in a manifest takes it out of the library's files.
    #[rift_tracing::timed("analysis.rows_apart", component = "analysis")]
    fn of(
        (tree, placements): (&[&IndexedFile], &[DocumentPlacement]),
        namespace: &crate::analyzer::module::PreparedModule,
        (base, previous): (&WorkspaceSemantics, Option<&AdmittedSources>),
    ) -> Self {
        // `Some(true)` for a file placed otherwise, `Some(false)` for other names alone.
        let differs = |index: usize| {
            let (path, placement) = (tree[index].path(), &placements[index]);
            let held = previous.and_then(|prior| prior.files.get(path));
            let adds_alike = base
                .rust_module_cache
                .as_ref()
                .is_none_or(|cache| cache.adds_alike(namespace, path.as_str()));
            let unit = placement.unit();
            let covered_alike = base.outside_modules.contains(unit)
                == namespace.outside_modules.contains(path.as_str())
                && base.crate_of(unit)
                    == namespace.rust_crates.get(path.as_str()).map(String::as_str);
            match held.filter(|_| adds_alike && covered_alike) {
                Some(held) if *held.placement == *placement => None,
                Some(held) => Some(!held.placement.places_alike(placement)),
                None => Some(true),
            }
        };
        let mut apart = Self::default();
        for (document, differs) in tree.iter().zip(each_position(tree.len(), differs)) {
            let rows = match differs {
                Some(true) => &mut apart.placed,
                Some(false) => &mut apart.published,
                None => continue,
            };
            rows.insert(document.path().clone());
        }
        apart
    }
}

/// What the preparation of the modules reads beside the files of the tree. The publications of
/// a workspace share one while it stays the same.
#[derive(Debug)]
pub(super) struct PlacedContext {
    texts: Vec<(rift_core::ProjectPath, rift_core::FileKey)>,
    /// `None` when nothing observed the build paths, which is not the same as no path.
    build_paths:
        Option<BTreeMap<rift_protocol::read::ProjectPath, Option<crate::ArchiveMemberKind>>>,
    syntax: rift_syntax::SyntaxLimits,
}

impl PlacedContext {
    /// The context of `input`: `held` while it is the same. `None` for one with a text no
    /// identity names.
    fn of(input: &ModulePlacementInput<'_>, held: Option<&Arc<Self>>) -> Option<Arc<Self>> {
        if let Some(held) = held.filter(|held| held.is_of(input)) {
            return Some(Arc::clone(held));
        }
        let texts = input
            .context_sources()
            .iter()
            .map(|source| Some((source.path().clone(), source.identity()?.clone())))
            .collect::<Option<Vec<_>>>()?;
        Some(Arc::new(Self {
            texts,
            build_paths: input.build_paths().cloned(),
            syntax: input.syntax(),
        }))
    }

    /// Whether `input` has these texts, each one under the same identity, these build paths
    /// and these limits.
    fn is_of(&self, input: &ModulePlacementInput<'_>) -> bool {
        let context = input.context_sources();
        self.syntax == input.syntax()
            && self.texts.len() == context.len()
            && self
                .texts
                .iter()
                .zip(context)
                .all(|((path, identity), source)| {
                    path == source.path() && Some(identity) == source.identity()
                })
            && self.build_paths.as_ref() == input.build_paths()
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let mut bytes = self
            .texts
            .capacity()
            .saturating_mul(std::mem::size_of::<(
                rift_core::ProjectPath,
                rift_core::FileKey,
            )>())
            .saturating_add(rift_protocol::btree_material_bytes::<
                rift_protocol::read::ProjectPath,
                Option<crate::ArchiveMemberKind>,
            >(
                self.build_paths.as_ref().map_or(0, BTreeMap::len)
            ));
        let mut tracker = tracker;
        for (path, identity) in &self.texts {
            let (held, next) = path.get_heap_size_with_tracker(tracker);
            bytes = bytes.saturating_add(held);
            let (held, next) = identity.get_heap_size_with_tracker(next);
            bytes = bytes.saturating_add(held);
            tracker = next;
        }
        (bytes, tracker)
    }
}

/// The tree in which a build placed its documents: what the preparation of the modules
/// reads of it, and the base the placements were compared with. The import roots and the
/// Rust target are read as well: both builds of an overlay get the same ones.
#[derive(Debug)]
pub(super) struct PlacedTree {
    files: Vec<PlacedFile>,
    context: Arc<PlacedContext>,
    base: Weak<rift_provider::PublicationSet>,
}

/// One file of a placed tree: its path, its identity and its facts.
type PlacedFile = (
    rift_core::ProjectPath,
    rift_core::FileKey,
    Weak<rift_syntax::SyntaxFacts>,
);

impl PlacedTree {
    /// The tree of `input`; `None` for a build whose documents are the whole of it, and
    /// for one without a `context`.
    fn of(input: &ModulePlacementInput<'_>, context: Option<&Arc<PlacedContext>>) -> Option<Self> {
        let tree = input.tree()?;
        let context = Arc::clone(context?);
        Some(Self {
            files: tree
                .documents
                .iter()
                .map(|document| {
                    let facts = Arc::downgrade(document.syntax_facts());
                    (document.path().clone(), document.file_key().clone(), facts)
                })
                .collect(),
            context,
            base: Arc::downgrade(tree.base.graph.publications()),
        })
    }

    /// Whether `documents` with the texts and the build paths of `input` are this tree. A
    /// file is the same one under the same identity and facts, a text under the same identity.
    fn is_of(&self, input: &ModulePlacementInput<'_>, documents: &[&IndexedFile]) -> bool {
        self.files.len() == documents.len()
            && self
                .files
                .iter()
                .zip(documents)
                .all(|((path, identity, facts), document)| {
                    path == document.path()
                        && identity == document.file_key()
                        && std::ptr::eq(facts.as_ptr(), Arc::as_ptr(document.syntax_facts()))
                })
            && self.context.is_of(input)
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (context, mut tracker) = rift_protocol::retained_arc_material(
            &self.context,
            tracker,
            PlacedContext::retained_size,
        );
        let mut bytes = self
            .files
            .capacity()
            .saturating_mul(std::mem::size_of::<PlacedFile>())
            .saturating_add(context);
        for (path, identity, _) in &self.files {
            let (held, next) = path.get_heap_size_with_tracker(tracker);
            bytes = bytes.saturating_add(held);
            let (held, next) = identity.get_heap_size_with_tracker(next);
            bytes = bytes.saturating_add(held);
            tracker = next;
        }
        (bytes, tracker)
    }
}

/// The modules of a tree with the placement of each document in them.
struct PlacedModules {
    limited_exports: bool,
    rows: ProjectPlacements,
    binding_dependents: Arc<BTreeMap<String, BTreeSet<String>>>,
    rust: Option<Arc<RustModuleCache>>,
    typescript: Option<Arc<TypeScriptModuleCache>>,
    python: Option<Arc<PythonModuleCache>>,
}

impl PlacedModules {
    fn reuse(
        input: &ModulePlacementInput<'_>,
        documents: &[&IndexedFile],
        retained: Option<Self>,
    ) -> Option<Self> {
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.placed_tree",
            { retained.or_else(|| PlacedModules::of_same_tree(input, documents)) }
        )
    }

    /// Refuses modules that differ from `whole` in what the build takes of them.
    #[cfg(test)]
    fn assert_same(&self, whole: &Self) {
        let (kept, rows) = (&self.rows, &whole.rows);
        assert_eq!(kept.placements, rows.placements, "kept placements");
        assert_eq!(kept.shared, rows.shared);
        assert_eq!(kept.outside_modules, rows.outside_modules);
        assert_eq!(kept.rust_crates, rows.rust_crates);
        assert_eq!(kept.apart.placed, rows.apart.placed);
        assert_eq!(kept.apart.published, rows.apart.published);
        assert_eq!(self.binding_dependents, whole.binding_dependents);
    }

    /// The modules of the whole tree of an overlay, when the build of its own files placed
    /// these very `documents`, texts and build paths over the same base.
    ///
    /// That build compared every file of the tree with the base. So a file it does not hold
    /// and did not find apart lies where the base has it, publishes the same names, and
    /// takes the same declarations from macros.
    fn of_same_tree(input: &ModulePlacementInput<'_>, documents: &[&IndexedFile]) -> Option<Self> {
        let own = input.module_preparation()?;
        let base = input.overlaid()?.base;
        let placed = own.placed_tree.as_ref()?;
        // Without a Rust file no preparation is held, and there is nothing to take from it.
        let rust = own.rust_module_cache.as_ref();
        let is_rust = |document: &&IndexedFile| {
            let language = rift_syntax::ShippedLanguage::of(document.syntax().language());
            language == Some(rift_syntax::ShippedLanguage::Rust)
        };
        if input.tree().is_some()
            || (rust.is_none() || base.rust_module_cache.is_none()) && documents.iter().any(is_rust)
            || own.captured_sources.owner.as_ref() != Some(input.namespace())
            || !std::ptr::eq(placed.base.as_ptr(), Arc::as_ptr(base.graph.publications()))
            || !placed.is_of(input, documents)
        {
            return None;
        }
        Self::from_held(own, base, documents, false)
    }

    /// The caller either checked each replacement against its base or needs
    /// the identical syntax facts from the earlier pass over this tree.
    fn from_held(
        own: &WorkspaceSemantics,
        base: &WorkspaceSemantics,
        documents: &[&IndexedFile],
        checked: bool,
    ) -> Option<Self> {
        let rust = own.rust_module_cache.as_ref();
        let mut rows = ProjectPlacements {
            placements: Vec::with_capacity(documents.len()),
            shared: Vec::new(),
            generated: Vec::with_capacity(documents.len()),
            outside_modules: BTreeSet::new(),
            rust_crates: BTreeMap::new(),
            apart: RowsApart::default(),
            #[cfg(test)]
            placed_files: 0,
        };
        // Where `own` or the base holds each document placed.
        let held = each_position(documents.len(), |at| {
            let document = documents[at];
            let path = document.path();
            let (holder, source) = match own.captured_sources.files.get(path) {
                Some(source) => (own, source),
                None if own.apart.holds(path) => return None,
                None => (base, base.captured_sources.files.get(path)?),
            };
            if !checked
                && !std::ptr::eq(source.facts.as_ptr(), Arc::as_ptr(document.syntax_facts()))
            {
                return None;
            }
            let unit = source.placement.unit();
            Some((
                source.placement.as_ref().clone(),
                source.generated.clone(),
                holder.outside_modules.contains(unit),
                holder.crate_of(unit),
            ))
        });
        for row in held {
            let (placement, generated, is_outside, name) = row?;
            if is_outside {
                rows.outside_modules.insert(placement.unit().clone());
            }
            if let Some(name) = name {
                let name = name.to_owned();
                rows.rust_crates.insert(placement.unit().clone(), name);
            }
            rows.placements.push(placement);
            rows.generated.push(generated);
        }
        for (path, modules) in rust.into_iter().flat_map(|rust| rust.shared_modules()) {
            let index = documents
                .binary_search_by(|document| document.path().as_str().cmp(path))
                .ok()?;
            let placement = &rows.placements[index];
            let shared = modules.iter().cloned();
            rows.shared
                .extend(shared.map(|module| (index, module.placement(placement))));
        }
        Some(Self {
            rows,
            limited_exports: false,
            binding_dependents: Arc::clone(&own.binding_dependents),
            rust: rust.map(Arc::clone),
            typescript: own.typescript_module_cache.clone(),
            python: own.python_module_cache.clone(),
        })
    }
}

/// Where the namespaces of a tree place the documents of one build.
struct ProjectPlacements {
    /// The placement of each document.
    placements: Vec<DocumentPlacement>,
    /// The other placements of shared Rust sources, with the index of their document.
    shared: Vec<(usize, DocumentPlacement)>,
    /// The facts of each document with the declarations macros generate in it.
    generated: Vec<Option<Arc<rift_syntax::SyntaxFacts>>>,
    /// The units no namespace reaches.
    outside_modules: BTreeSet<rift_core::SourceUnitId>,
    /// The crate of each Rust unit.
    rust_crates: BTreeMap<rift_core::SourceUnitId, String>,
    /// The files of the tree whose rows differ from its base's.
    apart: RowsApart,
    /// How many files of the tree were placed for this build.
    #[cfg(test)]
    placed_files: usize,
}

/// The selected documents, each one an admitted source of the input named once.
fn selected_sources<'source>(
    input: &ModulePlacementInput<'source>,
    documents: &[&'source IndexedFile],
) -> Result<Vec<SelectedFile<'source>>, RiftError> {
    let select = |document: &'source IndexedFile| SelectedFile {
        path: document.path(),
        source: document.source(),
        syntax: document.syntax(),
        identity: document.file_key().clone(),
    };
    if input.files().len() == documents.len()
        && documents
            .windows(2)
            .all(|pair| pair[0].path() < pair[1].path())
        && input
            .files()
            .iter()
            .zip(documents)
            .all(|(source, document)| {
                source.path() == document.path() && source.text().len() == document.source().len()
            })
    {
        return Ok(documents.iter().copied().map(select).collect());
    }
    let captured = input
        .files()
        .iter()
        .map(|source| (source.path(), source.text()))
        .collect::<BTreeMap<_, _>>();
    if documents.len() > captured.len() {
        return errors::analysis::package_input_identity_invalid().fail();
    }
    let mut selected = Vec::with_capacity(documents.len());
    let mut paths = BTreeSet::new();
    for document in documents {
        if !paths.insert(document.path())
            || captured
                .get(document.path())
                .is_none_or(|source| source.len() != document.source().len())
        {
            return errors::analysis::package_input_identity_invalid().fail();
        }
        selected.push(select(document));
    }
    Ok(selected)
}

#[cfg(test)]
mod tests;
